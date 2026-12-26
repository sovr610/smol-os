// SPDX-License-Identifier: GPL-3.0-or-later
//! A checkout's files as they are at a moment, kept as a git tree (D-140),
//! for taking back what an agent did ([`crate::turns`]) and for saying
//! which code a check was about ([`Shot::id`]).
//!
//! - **Exactly as they are:** git usually converts what it keeps (line
//!   ends, Git LFS, filters). Here it works with a control folder of
//!   TermOS's own as its git folder, whose settings and attributes convert
//!   nothing and name no program. The repository itself is only read, by
//!   git for looking ([`Checkout::look`]).
//! - **Apart from the user's work:** the objects go to
//!   `<git folder>/termos/objects`, which no branch, push or `git gc` of
//!   theirs knows; everything else to TermOS's state folder.
//! - **Quick:** the index of the last snapshot is kept, so git looks only
//!   into files with another size or time.
//! - **What is not in it is said** ([`Shot::left_out`]): large files,
//!   folders with too many new ones, too much that git keeps in another
//!   form, what cannot be read, repositories inside.
//!
//! A tree depends on the files, on what the user has tracked and on what is
//! ignored, never on the snapshots before: equal code has equal trees.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{BufRead as _, Read as _, Seek as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};
use termos_core::git::Said;
use termos_core::paths::{ensure_private_dir, plain};

use crate::changes::{Change, DiffLine, LineKind, MAX_DIFF, MAX_NEW, parse_diff, parse_diff_list};
use crate::checkout::{Checkout, IndexId, Own, copy_index, private_temp, take_index};
use crate::place::{Place, Way, blob_id, patiently};
use crate::worktrees::{self, NO_HOOKS, WorktreeError, file_name, git_failed};

/// An untracked folder with more files than this is left out whole.
const FOLDER_FILES: usize = 1000;
/// And one with more in its files.
const FOLDER_BYTES: u64 = 64 * 1024 * 1024;
/// How many files git is given at first, and the most in them. What is done
/// stays done when the time is up, but for the batch git was at. There are
/// more in the next one when that took less than [`BRIEF`]: git writes the
/// whole index each time.
const BATCH: usize = 500;
const BRIEF: Duration = Duration::from_millis(250);
const BATCH_BYTES: u64 = 8 * 1024 * 1024;
/// So many files are opened to see whether they can be read, before git does.
const MANY: usize = 2000;
/// A walk looks at the time after so many files.
const STRIDE: usize = 1000;
/// How long a checkout is left alone when somebody waits and it took too long
/// to look through ([`Error::Slow`]).
const REST: Duration = Duration::from_secs(60 * 60);
/// How often git may die, or a file be gone under its hands, before the
/// files that change all the time are left out; and then once more.
const TRIES: usize = 5;
/// The most looked at in a repository inside, to know whether it changed.
const MOST_INSIDE: usize = 10_000;
/// The most files whose permissions are remembered.
const MOST_PRIVATE: usize = 10_000;
/// How much a window's looks write before they begin anew.
const GLANCE_GROWS: u64 = 64 * 1024 * 1024;
/// The file that names the repository whose snapshots these are.
pub(crate) const WHOSE: &str = "repository";
/// The file that is as old as the last snapshot.
const USED: &str = "used";
/// How often a lock that somebody has is tried again, and how long at least.
const AGAIN: Duration = Duration::from_millis(20);
const SOON: Duration = Duration::from_millis(200);

const NOTHING: &str = if cfg!(windows) { "NUL" } else { "/dev/null" };

/// Every file as it is, whatever the repository's `.gitattributes` say.
/// (`!diff`: git tells text from binary by the content.)
const ATTRIBUTES: &str = "* -text !eol -crlf -ident !filter !working-tree-encoding !diff !merge\n";

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Git(#[from] WorktreeError),
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    /// The time was up. What is done is kept: the next one goes on there.
    #[error("there was no time to read all files; the next time goes on from there")]
    Unfinished,
    /// Somebody else has the lock.
    #[error("TermOS was at work on the turns of this repository, and did not come to an end")]
    Busy,
    /// Even its files' names took too long the last time.
    #[error("this folder takes too long to look through; it is tried again after an hour")]
    Slow,
    #[error("{0}")]
    Invalid(String),
}

pub(crate) type Result<T, E = Error> = std::result::Result<T, E>;

pub(crate) fn io_err(path: &Path) -> impl FnOnce(std::io::Error) -> Error + '_ {
    move |source| Error::Io {
        path: path.to_owned(),
        source,
    }
}

/// Why git did not do something.
#[derive(Debug)]
enum Fault {
    /// It died: a file became shorter while git read it.
    Died(Error),
    /// It said no.
    Refused(Error),
    /// Trying again does not help.
    Stop(Error),
}

impl From<Error> for Fault {
    fn from(e: Error) -> Self {
        Self::Stop(e)
    }
}

impl From<WorktreeError> for Fault {
    fn from(e: WorktreeError) -> Self {
        Self::Stop(e.into())
    }
}

impl From<Fault> for Error {
    fn from(f: Fault) -> Self {
        match f {
            Fault::Died(e) | Fault::Refused(e) | Fault::Stop(e) => e,
        }
    }
}

/// What a snapshot takes at most. Those with other sizes are not compared
/// with each other: the first one with new sizes looks into every file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// The largest file, in bytes.
    pub file: u64,
    /// The most untracked files, and the most bytes in them.
    pub new_files: usize,
    pub new_bytes: u64,
    /// The longest it may take ([`Error::Unfinished`]).
    pub time: Option<Duration>,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            file: 8 * 1024 * 1024,
            new_files: 5000,
            new_bytes: 128 * 1024 * 1024,
            time: None,
        }
    }
}

impl Limits {
    pub(crate) fn until(&self) -> Option<Instant> {
        self.time.and_then(|t| Instant::now().checked_add(t))
    }
}

/// Why something is not in a snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Why {
    /// A file that is too large.
    Large,
    /// A folder with too many new files, or too much in them.
    Many,
    /// It cannot be read, or never holds still.
    Unreadable,
    /// A repository of its own.
    Repository,
    /// One with more in it than is looked at.
    LargeRepository,
    /// Git has it in another form (Git LFS, a filter, line ends), and there
    /// is too much of that.
    Converted,
    /// New files that the user's git is not to look at.
    New,
}

impl Why {
    /// In words, after the name.
    pub fn text(self) -> &'static str {
        match self {
            Self::Large => "too large",
            Self::Many => "too many new files",
            Self::Unreadable => "cannot be read",
            Self::Repository => "a repository of its own",
            Self::LargeRepository => "a repository of its own, too large to compare",
            Self::Converted => "too much that git keeps in another form",
            Self::New => "git is set not to look at new files",
        }
    }
}

/// Something a snapshot does not have.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeftOut {
    /// A folder ends in `/`, and stands for everything in it; `.` is the
    /// whole checkout.
    pub path: String,
    pub why: Why,
    /// Its size, or that of everything in it.
    pub size: u64,
    /// When it, or the newest in it, was written (Unix milliseconds).
    pub time: i64,
    /// Of a large repository, instead of both: its commit and its index.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mark: Option<String>,
}

impl LeftOut {
    fn new(path: String, why: Why, size: u64, time: i64) -> Self {
        Self {
            path,
            why,
            size,
            time,
            mark: None,
        }
    }

    /// Whether `path` is this, or in it.
    pub fn covers(&self, path: &str) -> bool {
        covers(&self.path, path)
    }
}

/// Whether `path` is `what`, or in it.
pub(crate) fn covers(what: &str, path: &str) -> bool {
    let what = what.strip_suffix('/').unwrap_or(what);
    what == "."
        || path
            .strip_prefix(what)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// A checkout's files at a moment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shot {
    /// Git's id of the tree with the files.
    pub tree: String,
    /// The commit it was on; empty before the first.
    pub head: String,
    /// The branch it was on; empty on none.
    pub branch: String,
    /// When (Unix milliseconds).
    pub at: i64,
    /// By path.
    pub left_out: Vec<LeftOut>,
}

impl Shot {
    /// The same only for the same code: of the files in it by their
    /// content, of what was left out by size and time. (Ignored files are
    /// not in it.)
    pub fn id(&self) -> String {
        use sha2::Digest as _;
        let mut h = sha2::Sha256::new();
        h.update(&self.tree);
        for l in &self.left_out {
            h.update(format!("\0{}\0{}\0{}", l.path, l.size, l.time));
            if let Some(m) = &l.mark {
                h.update(format!("\0{m}"));
            }
        }
        hex(&h.finalize(), 20)
    }
}

fn hex(bytes: &[u8], most: usize) -> String {
    bytes
        .iter()
        .take(most)
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A short name for a path, always the same.
fn short(path: &Path, bytes: usize) -> String {
    use sha2::Digest as _;
    let hash = sha2::Sha256::digest(path.as_os_str().as_encoded_bytes());
    hex(&hash, bytes)
}

pub(crate) fn millis(t: std::io::Result<SystemTime>) -> i64 {
    t.ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or_default()
}

pub(crate) fn now() -> i64 {
    millis(Ok(SystemTime::now()))
}

/// A file in a tree.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Entry {
    /// As git writes it: `100644`, `100755` (a program), `120000` (a link).
    pub mode: String,
    /// Git's id of its content.
    pub id: String,
}

/// A path as git prints it. It need not be text.
type Name = Vec<u8>;

fn text(name: &[u8]) -> String {
    String::from_utf8_lossy(name).into_owned()
}

/// The folders `path` is in, the innermost first, without the top one.
fn folders_of(path: &[u8]) -> impl Iterator<Item = &[u8]> {
    path.iter()
        .enumerate()
        .rev()
        .filter(|(_, b)| **b == b'/')
        .map(|(i, _)| &path[..i])
}

// ---------------------------------------------------------------- where

/// Snapshots of one checkout.
#[derive(Debug, Clone)]
pub struct Shots {
    at: Own,
    /// The git folder that the repository's checkouts share.
    common: PathBuf,
    /// TermOS's folder for the repository.
    dir: PathBuf,
    /// The checkout's name in it.
    name: String,
    /// TermOS's state folder as git would list it, when it is in the
    /// checkout (a home folder that is a repository).
    own_state: Option<Name>,
}

/// Holds the lock on a repository's snapshots while it lives.
#[derive(Debug)]
pub(crate) struct Held {
    _file: std::fs::File,
}

/// An index and an object folder that are thrown away again, for a window
/// that looks every few seconds. The next look is quick for the last one.
#[derive(Debug, Default)]
pub struct Glance {
    dir: Option<tempfile::TempDir>,
    /// The last tree.
    tree: String,
    /// How large its objects may become, and whether they are.
    most: u64,
    full: bool,
}

impl Glance {
    pub fn new() -> Self {
        Self::default()
    }

    /// Its object folder, once there was a look.
    fn objects(&self) -> Option<PathBuf> {
        self.dir.as_ref().map(|d| d.path().join("objects"))
    }
}

/// Where a snapshot is worked on.
#[derive(Debug, Clone)]
struct Space {
    /// The control folder.
    ctl: PathBuf,
    index: PathBuf,
    /// A copy of the user's.
    theirs_index: PathBuf,
    /// [`Known`], and the paths that go with it.
    known: PathBuf,
    paths: PathBuf,
    objects: PathBuf,
    /// More object folders of TermOS's that are read.
    ours: Vec<PathBuf>,
    /// The repository's.
    theirs: PathBuf,
    /// It is kept, so what it needs of the repository's is copied.
    lasting: bool,
    /// Git is ended then.
    until: Option<Instant>,
}

/// Where `id` is in an object folder, when it is there by itself.
pub(crate) fn loose(objects: &Path, id: &str) -> PathBuf {
    let (two, rest) = id.split_at_checked(2).unwrap_or((id, ""));
    objects.join(two).join(rest)
}

/// Whether it can be git's id of something. What is in a file of TermOS's
/// is not given to git as an option.
pub(crate) fn is_id(id: &str) -> bool {
    matches!(id.len(), 40 | 64) && id.bytes().all(|b| b.is_ascii_hexdigit())
}

impl Space {
    fn has(&self, id: &str) -> bool {
        std::iter::once(&self.objects)
            .chain(&self.ours)
            .any(|o| loose(o, id).is_file())
    }

    /// Removes git's own lock on the index: whoever left it is dead, since
    /// one at a time works here.
    fn unlock(&self) -> Result<()> {
        let mut lock = self.index.as_os_str().to_owned();
        lock.push(".lock");
        let lock = PathBuf::from(lock);
        patiently(|| gone(std::fs::remove_file(&lock))).map_err(io_err(&lock))
    }

    /// Says that the index is from when its snapshot began. Git looks into
    /// a file that is as new as its index. It compares times by the second:
    /// a file that was read and then written once more, and an index that
    /// was done a second later, would hide that change for good.
    fn date(&self, begun: SystemTime) -> Result<()> {
        let set = std::fs::File::options()
            .write(true)
            .open(&self.index)
            .and_then(|f| f.set_modified(begun));
        gone(set).map_err(io_err(&self.index))
    }

    /// Forgets the index: the next snapshot looks into every file.
    fn forget(&self) -> Result<()> {
        for f in [&self.known, &self.paths, &self.index, &self.theirs_index] {
            gone(std::fs::remove_file(f)).map_err(io_err(f))?;
        }
        Ok(())
    }
}

/// Not there is as good as removed.
pub(crate) fn gone(r: std::io::Result<()>) -> std::io::Result<()> {
    match r {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Writes a file whole or not at all, unless it is so already.
pub(crate) fn put_file(file: &Path, body: &[u8]) -> Result<()> {
    if std::fs::read(file).is_ok_and(|b| b == body) {
        return Ok(());
    }
    let mut name = file.as_os_str().to_owned();
    name.push(format!(".{}.tmp", std::process::id()));
    let new = PathBuf::from(name);
    std::fs::write(&new, body)
        .and_then(|()| std::fs::rename(&new, file))
        .map_err(io_err(file))
}

/// What the index of the last snapshot was made of.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct Known {
    top: PathBuf,
    /// The limits that decide what is in it.
    limits: (u64, usize, u64),
    /// The user's index whose files are in it (`None`: a snapshot was not
    /// finished).
    user: Option<IndexId>,
    /// The last tree.
    pub(crate) tree: String,
    /// The commit's tree with which that one was made whole
    /// ([`Shots::make_whole`]).
    whole: Option<String>,
    /// Files and folders (these end in `/`) that others may not read, with
    /// their permissions: git does not keep those.
    pub(crate) private: BTreeMap<String, u32>,
    #[serde(skip)]
    paths: Paths,
}

/// Paths that a snapshot tells the next.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Paths {
    /// The untracked files in the index.
    new: HashSet<Name>,
    /// The tracked ones that are not in it.
    missing: HashSet<Name>,
    /// Where the user's index has a commit of another repository.
    inner: Vec<Name>,
    /// The tracked files that git does not have as they are here, with their
    /// sizes, whether they are in the index or too much.
    own: BTreeMap<Name, u64>,
}

impl Paths {
    /// Each with a letter that says which it is.
    fn write(&self) -> Vec<u8> {
        let mut out = Vec::new();
        let all = [
            (b'N', self.new.iter().collect::<BTreeSet<_>>()),
            (b'M', self.missing.iter().collect()),
            (b'I', self.inner.iter().collect()),
        ];
        for (kind, names) in all {
            for n in names {
                out.push(kind);
                out.extend_from_slice(n);
                out.push(0);
            }
        }
        for (n, size) in &self.own {
            out.extend(format!("C{size} ").into_bytes());
            out.extend_from_slice(n);
            out.push(0);
        }
        out
    }

    fn read(bytes: &[u8]) -> Self {
        let mut p = Self::default();
        for l in bytes.split(|b| *b == 0) {
            match l.split_first() {
                Some((b'N', n)) => {
                    p.new.insert(n.to_vec());
                }
                Some((b'M', n)) => {
                    p.missing.insert(n.to_vec());
                }
                Some((b'I', n)) => p.inner.push(n.to_vec()),
                Some((b'C', of)) => {
                    let mut parts = of.splitn(2, |b| *b == b' ');
                    let size = parts.next().map(text).and_then(|n| n.parse().ok());
                    if let (Some(size), Some(n)) = (size, parts.next()) {
                        p.own.insert(n.to_vec(), size);
                    }
                }
                _ => {}
            }
        }
        p
    }
}

impl Known {
    fn limits(l: &Limits) -> (u64, usize, u64) {
        (l.file, l.new_files, l.new_bytes)
    }

    fn header(s: &Space) -> Option<Self> {
        serde_json::from_slice(&std::fs::read(&s.known).ok()?).ok()
    }

    /// What is known of the index in `s`. One that nothing is known of, or
    /// that was made for something else, goes.
    fn read(s: &Space, top: &Path, l: &Limits) -> Result<Self> {
        if let Some(mut k) = Self::header(s)
            && k.top == top
            && k.limits == Self::limits(l)
            && s.index.is_file()
        {
            if !s.theirs_index.is_file() {
                k.user = None;
            }
            match std::fs::read(&s.paths) {
                Ok(b) => k.paths = Paths::read(&b),
                Err(_) => k.user = None,
            }
            // Somebody removed the objects.
            if s.lasting && !s.has(&k.tree) {
                k.tree.clear();
            }
            return Ok(k);
        }
        s.forget()?;
        Ok(Self {
            top: top.to_owned(),
            limits: Self::limits(l),
            ..Self::default()
        })
    }

    fn write(&self, s: &Space) -> Result<()> {
        let body = serde_json::to_vec(self).map_err(|e| Error::Invalid(e.to_string()))?;
        put_file(&s.paths, &self.paths.write())?;
        put_file(&s.known, &body)
    }
}

impl Shots {
    /// For the checkout `at`. Nothing is written yet.
    pub fn open(state_dir: &Path, at: &Own) -> Result<Self> {
        let state = std::path::absolute(state_dir).map_err(io_err(state_dir))?;
        let common = at.common_dir();
        let own_state = plain(worktrees::canonical(&state))
            .strip_prefix(at.path())
            .ok()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| {
                let mut n = p.to_string_lossy().replace('\\', "/").into_bytes();
                n.push(b'/');
                n
            });
        Ok(Self {
            at: at.clone(),
            dir: state.join("turns").join(short(&common, 8)),
            name: short(at.path(), 4),
            common,
            own_state,
        })
    }

    /// The checkout.
    pub fn checkout(&self) -> &Own {
        &self.at
    }

    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    /// The checkout's name in [`Self::dir`].
    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    /// TermOS's folder in the repository.
    pub(crate) fn in_repository(&self) -> PathBuf {
        self.common.join("termos")
    }

    pub(crate) fn objects(&self) -> PathBuf {
        self.in_repository().join("objects")
    }

    fn space(&self) -> Space {
        Space {
            ctl: self.dir.join("ctl"),
            index: self.dir.join(format!("index-{}", self.name)),
            theirs_index: self.dir.join(format!("copy-{}", self.name)),
            known: self.dir.join(format!("user-{}.json", self.name)),
            paths: self.dir.join(format!("paths-{}", self.name)),
            objects: self.objects(),
            ours: Vec::new(),
            theirs: self.common.join("objects"),
            lasting: true,
            until: None,
        }
    }

    fn space_in(&self, dir: &Path) -> Space {
        Space {
            ctl: dir.join("ctl"),
            index: dir.join("index"),
            theirs_index: dir.join("copy"),
            known: dir.join("user.json"),
            paths: dir.join("paths"),
            objects: dir.join("objects"),
            ours: Some(self.objects())
                .filter(|o| o.is_dir())
                .into_iter()
                .collect(),
            theirs: self.common.join("objects"),
            lasting: false,
            until: None,
        }
    }

    /// For reading objects, those of a glance too.
    fn reading(&self, g: Option<&Glance>) -> Space {
        let mut s = self.space();
        let ours = std::mem::replace(&mut s.objects, s.theirs.clone());
        for o in g.and_then(Glance::objects).into_iter().chain([ours]) {
            if o.is_dir() {
                s.ours.push(o);
            }
        }
        // Git wants the first one to be there.
        if !s.ours.is_empty() {
            s.objects = s.ours.remove(0);
        }
        s
    }

    /// One at a time works on a repository's snapshots.
    pub(crate) fn lock(&self, until: Option<Instant>) -> Result<Held> {
        // A program that is being started has it a moment longer than the
        // one that let go of it.
        let until = until.map(|u| u.max(Instant::now() + SOON));
        for d in [self.dir.parent().unwrap_or(&self.dir), &self.dir] {
            ensure_private_dir(d).map_err(io_err(d))?;
        }
        let path = self.dir.join("lock");
        loop {
            let file = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&path)
                .map_err(io_err(&path))?;
            match until {
                None => file.lock().map_err(io_err(&path))?,
                Some(until) => loop {
                    match file.try_lock() {
                        Ok(()) => break,
                        Err(std::fs::TryLockError::WouldBlock) if Instant::now() < until => {
                            std::thread::sleep(AGAIN);
                        }
                        Err(std::fs::TryLockError::WouldBlock) => return Err(Error::Busy),
                        Err(std::fs::TryLockError::Error(e)) => return Err(io_err(&path)(e)),
                    }
                },
            }
            // Whoever had it may have removed it all ([`Self::forget`]).
            #[cfg(unix)]
            let there = {
                use std::os::unix::fs::MetadataExt as _;
                let number = |m: std::io::Result<std::fs::Metadata>| m.ok().map(|m| m.ino());
                number(file.metadata()) == number(std::fs::metadata(&path))
            };
            #[cfg(not(unix))]
            let there = path.exists();
            if there {
                return Ok(Held { _file: file });
            }
            ensure_private_dir(&self.dir).map_err(io_err(&self.dir))?;
        }
    }

    /// Removes everything TermOS keeps of this repository's files.
    pub(crate) fn forget(&self, held: Held) -> Result<()> {
        let (ours, mut objects) = (self.in_repository(), self.objects());
        // A link that somebody put there goes, and not what it leads to.
        if ours.is_symlink() {
            objects.clone_from(&ours);
        }
        gone(std::fs::remove_dir_all(&objects)).map_err(io_err(&objects))?;
        // Other things of TermOS's may be there.
        let _ = std::fs::remove_dir(&ours);
        for e in std::fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_name() != "lock")
        {
            let p = e.path();
            let done = if e.file_type().is_ok_and(|t| t.is_dir()) {
                std::fs::remove_dir_all(&p)
            } else {
                std::fs::remove_file(&p)
            };
            gone(done).map_err(io_err(&p))?;
        }
        // The lock goes last. Windows does not remove a file that is open.
        let held = (!cfg!(windows)).then_some(held);
        let _ = std::fs::remove_dir_all(&self.dir);
        drop(held);
        Ok(())
    }
}

// ---------------------------------------------------------------- git

/// Git finds nothing of the shell's TermOS was started from, but for where
/// the user's settings are, and says things in English.
fn plain_env(c: &mut Command) {
    const STAY: [&str; 4] = [
        "GIT_EXEC_PATH",
        "GIT_CONFIG_GLOBAL",
        "GIT_CONFIG_SYSTEM",
        "GIT_CONFIG_NOSYSTEM",
    ];
    for (k, _) in std::env::vars_os() {
        let name = k.to_string_lossy().to_ascii_uppercase();
        if name.starts_with("GIT_") && !STAY.contains(&name.as_str()) {
            c.env_remove(k);
        }
    }
    c.env("LC_ALL", "C");
}

/// The same command once more.
fn again(like: &Command) -> Command {
    let mut c = Command::new(like.get_program());
    plain_env(&mut c);
    c.args(like.get_args()).stdin(Stdio::null());
    for (k, v) in like.get_envs() {
        match v {
            Some(v) => c.env(k, v),
            None => c.env_remove(k),
        };
    }
    c
}

/// For git's standard input. (A file: git may end before it read it all.)
fn given(bytes: &[u8]) -> Result<Stdio> {
    let write = || -> std::io::Result<std::fs::File> {
        let mut f = tempfile::tempfile()?;
        f.write_all(bytes)?;
        f.rewind()?;
        Ok(f)
    };
    Ok(write().map_err(io_err(&std::env::temp_dir()))?.into())
}

/// Whether a signal ended it, or on Windows what stands for one.
fn died(s: ExitStatus) -> bool {
    !s.code().is_some_and(|c| (0..=128).contains(&c))
}

/// Whether somebody waits, and the time is up.
pub(crate) fn is_up(until: Option<Instant>) -> bool {
    until.is_some_and(|u| Instant::now() >= u)
}

/// When half of the time that is left is up: for something that can also be
/// done later, and is not to use up what the rest needs.
pub(crate) fn half(until: Option<Instant>) -> Option<Instant> {
    let now = Instant::now();
    until.map(|u| now + u.saturating_duration_since(now) / 2)
}

fn run(c: Command, args: &[&str], input: Option<&[u8]>) -> Result<Said, Fault> {
    run_until(c, args, input, None)
}

/// [`Error::Unfinished`] when git is not done at `until`.
fn run_until(
    mut c: Command,
    args: &[&str],
    input: Option<&[u8]>,
    until: Option<Instant>,
) -> Result<Said, Fault> {
    if is_up(until) {
        return Err(Error::Unfinished.into());
    }
    c.args(args);
    if let Some(i) = input {
        c.stdin(given(i)?);
    }
    let said = termos_core::git::run_until(c, None, until).map_err(|e| match e.kind() {
        std::io::ErrorKind::TimedOut if is_up(until) => Error::Unfinished,
        std::io::ErrorKind::TimedOut => WorktreeError::Invalid(e.to_string()).into(),
        _ => WorktreeError::NoGit(e).into(),
    })?;
    if said.status.success() {
        return Ok(said);
    }
    let status = said.status;
    let e = git_failed(
        args,
        &std::process::Output {
            status,
            stdout: said.out,
            stderr: said.err,
        },
    );
    Err(if died(status) {
        Fault::Died(e.into())
    } else {
        Fault::Refused(e.into())
    })
}

/// Object folders for `GIT_ALTERNATE_OBJECT_DIRECTORIES`: one with a
/// separator in its name goes in quotes.
fn alternates(dirs: &[&PathBuf]) -> std::ffi::OsString {
    let separator = if cfg!(windows) { b';' } else { b':' };
    let mut out = Vec::new();
    for d in dirs {
        if !out.is_empty() {
            out.push(separator);
        }
        let mut name = d.as_os_str().as_encoded_bytes().to_vec();
        if cfg!(windows) {
            name.iter_mut()
                .filter(|b| **b == b'\\')
                .for_each(|b| *b = b'/');
        }
        if !name.contains(&separator) && !name.contains(&b'\n') && !name.contains(&b'"') {
            out.extend(name);
            continue;
        }
        out.push(b'"');
        for b in name {
            match b {
                b'\n' => out.extend(b"\\n"),
                b'"' | b'\\' => out.extend([b'\\', b]),
                b => out.push(b),
            }
        }
        out.push(b'"');
    }
    file_name(&out).into_os_string()
}

/// The user's git for this checkout, for looking, and what of their
/// settings matters here.
struct Asked {
    look: Command,
    /// The control folder's settings.
    config: String,
    /// `status.showUntrackedFiles=no`: they do not want new files looked at
    /// (a home folder kept in git, with its keys).
    tracked_only: bool,
    until: Option<Instant>,
}

/// Git reads these as `true`.
fn truth(value: Option<&str>) -> bool {
    value.is_none_or(|v| {
        !matches!(
            v.to_ascii_lowercase().as_str(),
            "" | "0" | "false" | "no" | "off"
        )
    })
}

/// What `git config -z --get-regexp` said, as the control folder's
/// settings, and whether only tracked files are looked at.
fn read_settings(said: &str) -> (String, bool) {
    let mut core: BTreeMap<&str, bool> = BTreeMap::new();
    let (mut format, mut tracked_only) = (None, false);
    // `NAME\nVALUE\0`; the last one counts.
    for l in said.split('\0').filter(|l| !l.is_empty()) {
        let (name, value) = match l.split_once('\n') {
            Some((n, v)) => (n, Some(v)),
            None => (l, None),
        };
        match name {
            "extensions.objectformat" => {
                format = value.filter(|v| v.bytes().all(|b| b.is_ascii_alphanumeric()));
            }
            "status.showuntrackedfiles" => tracked_only = !truth(value),
            _ => {
                if let Some(n) = name.strip_prefix("core.") {
                    core.insert(n, truth(value));
                }
            }
        }
    }
    let mut out = String::from("[core]\n\trepositoryformatversion = 1\n\tbare = false\n");
    for (name, on) in core {
        out.push_str(&format!("\t{name} = {on}\n"));
    }
    if let Some(f) = format {
        out.push_str(&format!("[extensions]\n\tobjectformat = {f}\n"));
    }
    (out, tracked_only)
}

impl Asked {
    fn new(at: &Own, until: Option<Instant>) -> Result<Self> {
        let look = match termos_core::git::look_until(at.path(), until) {
            Some(l) => l.git,
            None if is_up(until) => return Err(Error::Unfinished),
            None => at.look()?.0,
        };
        const NAMES: &str = r"^(core\.(filemode|symlinks|ignorecase|precomposeunicode|longpaths)|extensions\.objectformat|status\.showuntrackedfiles)$";
        let args = ["config", "-z", "--get-regexp", NAMES];
        let said = match run_until(again(&look), &args, None, until) {
            Ok(s) => String::from_utf8_lossy(&s.out).into_owned(),
            // There are none.
            Err(Fault::Refused(_)) => String::new(),
            Err(e) => return Err(e.into()),
        };
        let (config, tracked_only) = read_settings(&said);
        Ok(Self {
            look,
            config,
            tracked_only,
            until,
        })
    }

    fn run(&self, args: &[&str]) -> Result<Said, Fault> {
        run_until(again(&self.look), args, None, self.until)
    }

    /// The commit, its tree and the branch.
    fn head(&self) -> Result<(String, Option<String>, String)> {
        let all = [
            "rev-parse",
            "HEAD^{commit}",
            "HEAD^{tree}",
            "--symbolic-full-name",
            "HEAD",
        ];
        let name = |full: &str| {
            full.strip_prefix("refs/heads/")
                .unwrap_or_default()
                .to_owned()
        };
        match self.run(&all) {
            Ok(s) => {
                let said = String::from_utf8_lossy(&s.out).into_owned();
                let mut lines = said.lines().map(str::to_owned);
                let mut line = || lines.next().unwrap_or_default();
                let (commit, tree) = (line(), line());
                Ok((commit, Some(tree).filter(|t| is_id(t)), name(&line())))
            }
            // Before the first commit.
            Err(Fault::Refused(_)) => {
                let b = self.run(&["symbolic-ref", "--quiet", "HEAD"]);
                let b = b.map(|s| text(s.out.trim_ascii())).unwrap_or_default();
                Ok((String::new(), None, name(&b)))
            }
            Err(e) => Err(e.into()),
        }
    }
}

/// `MODE ID STAGE\tPATH`: the files, and the commits of other repositories.
fn parse_stages(list: &[u8]) -> (HashSet<Name>, Vec<Name>) {
    let (mut files, mut inner) = (HashSet::new(), Vec::new());
    for l in list.split(|b| *b == 0) {
        let Some(tab) = l.iter().position(|b| *b == b'\t') else {
            continue;
        };
        let path = l[tab + 1..].to_vec();
        if l.starts_with(b"160000 ") {
            inner.push(path);
        } else {
            files.insert(path);
        }
    }
    (files, inner)
}

/// `MODE TYPE ID\tPATH` of `git ls-tree -z`, without other repositories'
/// commits.
fn parse_tree(list: &str) -> HashMap<String, Entry> {
    list.split('\0')
        .filter_map(|l| {
            let (meta, path) = l.split_once('\t')?;
            let mut cols = meta.split(' ');
            let (mode, kind, id) = (cols.next()?, cols.next()?, cols.next()?);
            (kind == "blob").then(|| {
                let e = Entry {
                    mode: mode.to_owned(),
                    id: id.to_owned(),
                };
                (path.to_owned(), e)
            })
        })
        .collect()
}

/// The folders git could not look into, or whose `.gitignore` it could not
/// read, by its warnings. For one that is not understood it is the whole
/// checkout.
fn parse_unreadable(said: &str) -> BTreeSet<String> {
    said.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let named = |start| Some(l.strip_prefix(start)?.rsplit_once("': ")?.0);
            named("warning: could not open directory '")
                .or_else(|| named("warning: unable to access '")?.strip_suffix(".gitignore"))
                .map(|folder| folder.trim_end_matches('/'))
                .filter(|f| !f.is_empty())
                .map_or_else(|| ".".to_owned(), |f| format!("{f}/"))
        })
        .collect()
}

impl Shots {
    /// Git with a control folder of TermOS's.
    fn git(&self, s: &Space) -> Command {
        let mut c = Command::new(termos_core::programs::git());
        plain_env(&mut c);
        let more: Vec<&PathBuf> = s.ours.iter().chain([&s.theirs]).collect();
        c.arg("-C")
            .arg(self.at.path())
            .args(["-c", "core.fsmonitor=false"])
            .args(["-c", NO_HOOKS])
            .args(["-c", "core.autocrlf=false"])
            .args(["-c", "core.splitIndex=false"])
            .args(["-c", "core.bigFileThreshold=8m"])
            // Git before 2.32 still reads the user's own settings.
            .args(["-c", "core.ignoreStat=false"])
            .args(["-c", "core.trustctime=true"])
            .env("GIT_DIR", &s.ctl)
            .env("GIT_WORK_TREE", self.at.path())
            .env("GIT_INDEX_FILE", &s.index)
            .env("GIT_OBJECT_DIRECTORY", &s.objects)
            .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", alternates(&more))
            .env("GIT_CONFIG_GLOBAL", NOTHING)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_ALLOW_PROTOCOL", "none")
            .stdin(Stdio::null());
        c
    }

    /// Asks it something, in the time there is.
    fn ask(&self, s: &Space, args: &[&str], input: Option<&[u8]>) -> Result<Said, Fault> {
        run_until(self.git(s), args, input, s.until)
    }

    /// Writes the control folder, and takes out what else is there: git
    /// reads it.
    fn control(&self, s: &Space, config: &str) -> Result<()> {
        ensure_private_dir(&s.ctl).map_err(io_err(&s.ctl))?;
        let info = s.ctl.join("info");
        for (dir, names) in [
            (&s.ctl, &["HEAD", "config", "refs", "objects", "info"][..]),
            (&info, &["attributes"]),
            (&s.ctl.join("refs"), &[]),
            (&s.ctl.join("objects"), &[]),
        ] {
            std::fs::create_dir_all(dir).map_err(io_err(dir))?;
            for e in std::fs::read_dir(dir).map_err(io_err(dir))?.flatten() {
                if names.iter().any(|n| e.file_name() == *n) {
                    continue;
                }
                let p = e.path();
                let _ = std::fs::remove_file(&p).or_else(|_| std::fs::remove_dir_all(&p));
            }
        }
        put_file(&s.ctl.join("HEAD"), b"ref: refs/heads/x\n")?;
        put_file(&s.ctl.join("config"), config.as_bytes())?;
        put_file(&info.join("attributes"), ATTRIBUTES.as_bytes())
    }

    /// Git for reading objects. The control folder is there after the first
    /// snapshot.
    fn reader(&self, g: Option<&Glance>) -> Result<(Command, Space)> {
        let s = self.reading(g);
        if !s.ctl.join("config").is_file() {
            for d in [self.dir.parent().unwrap_or(&self.dir), &self.dir] {
                ensure_private_dir(d).map_err(io_err(d))?;
            }
            self.control(&s, &Asked::new(&self.at, None)?.config)?;
        }
        Ok((self.git(&s), s))
    }
}

// ---------------------------------------------------------------- taking one

/// An untracked file.
#[derive(Debug, Clone, PartialEq, Eq)]
struct New {
    path: Name,
    size: u64,
    time: i64,
}

/// What is in a folder.
#[derive(Debug, Clone, Copy, Default)]
struct Sum {
    files: usize,
    bytes: u64,
    time: i64,
}

impl Sum {
    fn add(&mut self, files: usize, bytes: u64, time: i64) {
        self.files += files;
        self.bytes = self.bytes.saturating_add(bytes);
        self.time = self.time.max(time);
    }

    /// The folder left out.
    fn left_out(self, folder: &[u8], why: Why) -> LeftOut {
        let path = if folder.is_empty() {
            ".".to_owned()
        } else {
            text(folder) + "/"
        };
        LeftOut::new(path, why, self.bytes, self.time)
    }
}

/// Takes out of the untracked files what is too much. `tracked` gives the
/// folders with a tracked file in them.
fn thin(
    mut files: Vec<New>,
    l: &Limits,
    tracked: impl FnOnce() -> Result<HashSet<Name>>,
) -> Result<(Vec<New>, Vec<LeftOut>)> {
    let mut left = Vec::new();
    files.retain(|f| {
        if f.size > l.file {
            left.push(LeftOut::new(text(&f.path), Why::Large, f.size, f.time));
        }
        f.size <= l.file
    });
    let mut all = Sum::default();
    for f in &files {
        all.add(1, f.size, f.time);
    }
    if all.files <= FOLDER_FILES.min(l.new_files) && all.bytes <= FOLDER_BYTES.min(l.new_bytes) {
        return Ok((files, left));
    }
    let tracked = tracked()?;
    // New folders, the deepest first: one that is left out does not count
    // for those around it.
    let mut sums: HashMap<&[u8], Sum> = HashMap::new();
    for f in &files {
        for (i, folder) in folders_of(&f.path).enumerate() {
            if tracked.contains(folder) {
                break;
            }
            let s = sums.entry(folder).or_default();
            if i == 0 {
                s.add(1, f.size, f.time);
            }
        }
    }
    let mut order: Vec<&[u8]> = sums.keys().copied().collect();
    order.sort_by_key(|f| (Reverse(f.iter().filter(|b| **b == b'/').count()), *f));
    let mut out: HashSet<Name> = HashSet::new();
    for folder in order {
        let s = sums[folder];
        if s.files > FOLDER_FILES || s.bytes > FOLDER_BYTES {
            left.push(s.left_out(folder, Why::Many));
            out.insert(folder.to_vec());
        } else if let Some(around) = folders_of(folder).next()
            && let Some(a) = sums.get_mut(around)
        {
            a.add(s.files, s.bytes, s.time);
        }
    }
    files.retain(|f| !folders_of(&f.path).any(|p| out.contains(p)));
    // Then the largest groups, until the rest fits: a new folder is one,
    // and so are the new files beside tracked ones.
    let group = |f: &New| -> Name {
        folders_of(&f.path)
            .take_while(|p| !tracked.contains(*p))
            .last()
            .or_else(|| folders_of(&f.path).next())
            .unwrap_or_default()
            .to_vec()
    };
    let mut groups: BTreeMap<Name, Sum> = BTreeMap::new();
    let mut all = Sum::default();
    for f in &files {
        all.add(1, f.size, f.time);
        groups.entry(group(f)).or_default().add(1, f.size, f.time);
    }
    let mut out: HashSet<Name> = HashSet::new();
    while all.files > l.new_files || all.bytes > l.new_bytes {
        let count = all.files > l.new_files;
        let most = groups
            .iter()
            .filter(|(g, _)| !out.contains(*g))
            .max_by_key(|(g, s)| {
                let much = if count { s.files as u64 } else { s.bytes };
                (much, Reverse(*g))
            });
        let Some((g, s)) = most else { break };
        all.files -= s.files;
        all.bytes = all.bytes.saturating_sub(s.bytes);
        left.push(s.left_out(g, Why::Many));
        out.insert(g.clone());
    }
    files.retain(|f| !out.contains(&group(f)));
    Ok((files, left))
}

/// By path, each once, and nothing in a folder that is left out itself.
fn tidy(mut left: Vec<LeftOut>) -> Vec<LeftOut> {
    left.sort_by(|a, b| a.path.cmp(&b.path));
    left.dedup_by(|a, b| a.path == b.path);
    let whole: HashSet<String> = left
        .iter()
        .filter_map(|l| l.path.strip_suffix('/'))
        .map(str::to_owned)
        .collect();
    left.retain(|l| {
        let path = l.path.trim_end_matches('/');
        !folders_of(path.as_bytes()).any(|f| whole.contains(text(f).as_str()))
    });
    left
}

/// What is where the user's git has a file.
enum Stand {
    /// A file or a link, which goes in.
    In(std::fs::Metadata),
    /// Nothing to keep.
    Out,
    LeftOut(LeftOut),
}

/// The folders that were looked at. `None`: there is no real one.
type Folders = HashMap<Name, Option<std::fs::Metadata>>;

/// Whether the folder `path` is a real one, all the way.
fn real_folder(top: &Path, path: &[u8], seen: &mut Folders) -> bool {
    if path.is_empty() {
        return true;
    }
    if let Some(known) = seen.get(path) {
        return known.is_some();
    }
    let real = real_folder(top, folders_of(path).next().unwrap_or_default(), seen)
        .then(|| std::fs::symlink_metadata(top.join(file_name(path))).ok())
        .flatten()
        .filter(|m| m.is_dir() && !m.is_symlink());
    seen.insert(path.to_vec(), real.clone());
    real.is_some()
}

/// `open`: also whether it can be read.
fn stand(top: &Path, path: &[u8], folders: &mut Folders, largest: u64, open: bool) -> Stand {
    let file = top.join(file_name(path));
    let left = |why, m: Option<&std::fs::Metadata>| {
        Stand::LeftOut(LeftOut::new(
            text(path),
            why,
            m.map_or(0, std::fs::Metadata::len),
            m.map_or(0, |m| millis(m.modified())),
        ))
    };
    let m = match std::fs::symlink_metadata(&file) {
        Ok(m) => m,
        Err(e) => {
            use std::io::ErrorKind::{InvalidFilename, NotADirectory, NotFound};
            // (Windows has no files with some names.)
            return match e.kind() {
                NotFound | NotADirectory | InvalidFilename => Stand::Out,
                _ => left(Why::Unreadable, None),
            };
        }
    };
    if !real_folder(top, folders_of(path).next().unwrap_or_default(), folders) {
        return Stand::Out;
    }
    if m.is_symlink() {
        Stand::In(m)
    } else if !m.is_file() {
        Stand::Out
    } else if m.len() > largest {
        left(Why::Large, Some(&m))
    } else if open && std::fs::File::open(&file).is_err() {
        left(Why::Unreadable, Some(&m))
    } else {
        Stand::In(m)
    }
}

/// The size of everything in a repository inside, when the newest was
/// written, and whether that is all: there can be too much to look at.
fn measure(dir: &Path, common: &Path, until: Option<Instant>) -> Result<(u64, i64, bool)> {
    // Another worktree of the same repository is no part of this one.
    if let Some(git) = worktrees::read_git_file(&dir.join(".git"))
        && plain(worktrees::canonical(&git)).starts_with(common.join("worktrees"))
    {
        return Ok((0, 0, true));
    }
    let (mut bytes, mut newest, mut seen) = (0u64, 0i64, 0usize);
    let mut todo = vec![dir.to_owned()];
    while let Some(d) = todo.pop() {
        if let Ok(m) = std::fs::symlink_metadata(&d) {
            newest = newest.max(millis(m.modified()));
        }
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            if e.file_name() == ".git" {
                continue;
            }
            seen += 1;
            if seen > MOST_INSIDE {
                return Ok((bytes, newest, false));
            }
            if seen.is_multiple_of(STRIDE) && is_up(until) {
                return Err(Error::Unfinished);
            }
            let Ok(m) = std::fs::symlink_metadata(e.path()) else {
                continue;
            };
            if m.is_dir() {
                todo.push(e.path());
            } else {
                bytes = bytes.saturating_add(m.len());
                newest = newest.max(millis(m.modified()));
            }
        }
    }
    Ok((bytes, newest, true))
}

/// What says that something was done in a repository inside that is too large
/// to look at: another commit, or another index. A file that was changed and
/// not staged is not noticed; the same when nothing was done.
fn mark_of(dir: &Path, until: Option<Instant>) -> Result<String, Fault> {
    let Some(look) = termos_core::git::look_until(dir, until) else {
        return Ok(String::new());
    };
    let ask = |what: &str| match run_until(again(&look.git), &["rev-parse", what], None, until) {
        Ok(said) => Ok(text(said.out.trim_ascii())),
        // Before the first commit.
        Err(Fault::Refused(_)) => Ok(String::new()),
        Err(e) => Err(e),
    };
    let (git, commit) = (ask("--absolute-git-dir")?, ask("HEAD^{commit}")?);
    let index = std::fs::metadata(Path::new(&git).join("index")).ok();
    let (size, time) = index.map_or((0, 0), |m| (m.len(), millis(m.modified())));
    Ok(format!("{commit} {size} {time}"))
}

/// The largest of these files, by their sizes, that are too much together:
/// the smaller ones stay.
fn surplus(sizes: &BTreeMap<Name, u64>, most: u64) -> BTreeSet<Name> {
    if sizes.values().fold(0u64, |a, b| a.saturating_add(*b)) <= most {
        return BTreeSet::new();
    }
    let mut order: Vec<(u64, &Name)> = sizes.iter().map(|(n, size)| (*size, n)).collect();
    order.sort_unstable();
    let mut all = 0u64;
    order
        .into_iter()
        .filter_map(|(size, n)| {
            all = all.saturating_add(size);
            (all > most).then(|| n.clone())
        })
        .collect()
}

/// These files left out: by their folders when they are very many, since each
/// turn has the list.
fn converted(top: &Path, files: &BTreeSet<Name>) -> Vec<LeftOut> {
    let each = files.iter().map(|n| {
        let m = std::fs::symlink_metadata(top.join(file_name(n))).ok();
        let size = m.as_ref().map_or(0, std::fs::Metadata::len);
        (n, size, m.map_or(0, |m| millis(m.modified())))
    });
    if files.len() <= FOLDER_FILES {
        return each
            .map(|(n, size, time)| LeftOut::new(text(n), Why::Converted, size, time))
            .collect();
    }
    let mut folders: BTreeMap<&[u8], Sum> = BTreeMap::new();
    for (n, size, time) in each {
        // A name without a folder stands for itself.
        let folder = folders_of(n).next().unwrap_or(n);
        folders.entry(folder).or_default().add(1, size, time);
    }
    folders
        .into_iter()
        .map(|(folder, s)| {
            if files.contains(folder) {
                LeftOut::new(text(folder), Why::Converted, s.bytes, s.time)
            } else {
                s.left_out(folder, Why::Converted)
            }
        })
        .collect()
}

/// The permissions of a file or folder that others may do less with than
/// with a file that is made now.
fn private_mode(m: &std::fs::Metadata, usual: u32) -> Option<u32> {
    #[cfg(unix)]
    {
        let mode = std::os::unix::fs::PermissionsExt::mode(&m.permissions()) & 0o777;
        (!m.is_symlink() && usual & 0o066 & !mode != 0).then_some(mode)
    }
    #[cfg(not(unix))]
    {
        let _ = (m, usual);
        None
    }
}

/// The permissions of a file that was just made.
fn usual_mode(file: &Path) -> u32 {
    #[cfg(unix)]
    return std::fs::metadata(file).map_or(0, |m| {
        std::os::unix::fs::PermissionsExt::mode(&m.permissions()) & 0o777
    });
    #[cfg(not(unix))]
    {
        let _ = file;
        0
    }
}

/// What the user's git knows and what else is there.
struct Listed {
    user: IndexId,
    /// What they track, when their index is another one than last time.
    tracked: Option<HashSet<Name>>,
    inner: Vec<Name>,
    new: Vec<New>,
    left: Vec<LeftOut>,
}

impl Shots {
    /// Keeps the files as they are now.
    pub fn take(&self, l: &Limits) -> Result<Shot> {
        let until = l.until();
        let held = self.lock(until)?;
        Ok(self.take_in(&held, l, until)?.0)
    }

    /// The first look, which reads from the disk, before somebody waits for
    /// one: it does not count when it takes too long.
    pub fn warm_up(&self, l: &Limits) -> Result<()> {
        if self.is_slow() {
            return Err(Error::Slow);
        }
        let done = self.take(l);
        let _ = std::fs::remove_file(self.slow_note());
        done.map(|_| ())
    }

    /// [`Self::take`] with the lock held, and what is known of its index.
    pub(crate) fn take_in(
        &self,
        _held: &Held,
        l: &Limits,
        until: Option<Instant>,
    ) -> Result<(Shot, Known)> {
        for d in [self.in_repository(), self.objects()] {
            ensure_private_dir(&d).map_err(io_err(&d))?;
        }
        // For cleaning, when no agent works here any more.
        let whose = self.common.as_os_str().as_encoded_bytes();
        put_file(&self.dir.join(WHOSE), whose)?;
        let used = self.dir.join(USED);
        std::fs::write(&used, "").map_err(io_err(&used))?;
        let s = Space {
            until,
            ..self.space()
        };
        self.snapshot(&s, l)
    }

    /// The checkouts whose snapshots are in `dir`.
    pub(crate) fn checkouts_in(dir: &Path) -> Vec<PathBuf> {
        let list = std::fs::read_dir(dir).into_iter().flatten().flatten();
        list.filter(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.starts_with("user-") && name.ends_with(".json")
        })
        .filter_map(|e| serde_json::from_slice::<Known>(&std::fs::read(e.path()).ok()?).ok())
        .map(|k| k.top)
        .collect()
    }

    /// When the last snapshot of one of the checkouts was taken (Unix
    /// milliseconds).
    pub(crate) fn last_used(&self) -> i64 {
        // It is written each time.
        millis(std::fs::metadata(self.dir.join(USED)).and_then(|m| m.modified()))
    }

    fn slow_note(&self) -> PathBuf {
        self.dir.join(format!("slow-{}", self.name))
    }

    /// Whether looking through this checkout took too long a while ago.
    fn is_slow(&self) -> bool {
        std::fs::metadata(self.slow_note())
            .and_then(|m| m.modified())
            .is_ok_and(|t| t.elapsed().is_ok_and(|e| e < REST))
    }

    /// Notes that looking through it takes too long, when it had most of the
    /// time. (Else something before it did: a lock, or many new files.)
    pub(crate) fn note_slow(&self, begun: Instant, l: &Limits) {
        if l.time.is_some_and(|t| begun.elapsed() * 2 >= t) {
            let _ = std::fs::write(self.slow_note(), "");
        }
    }

    /// The files as they are now, without keeping them: what `g` holds goes
    /// with it, and what only an earlier look saw can go before. Its tree is
    /// the one [`Self::take`] would give.
    pub fn glance(&self, g: &mut Glance) -> Result<Shot> {
        let l = Limits::default();
        // Every version of a file that is written all the time is in it.
        if g.full {
            *g = Glance::new();
        }
        let dir = match &g.dir {
            Some(d) => d.path().to_owned(),
            None => {
                let d = private_temp("termos-look-")?;
                self.begin_with(&self.space_in(d.path()), &l);
                g.dir.insert(d).path().to_owned()
            }
        };
        let s = self.space_in(&dir);
        std::fs::create_dir_all(&s.objects).map_err(io_err(&s.objects))?;
        let shot = self.snapshot(&s, &l)?.0;
        if shot.tree != g.tree {
            let size = measure(&s.objects, &self.common, None)?.0;
            if g.tree.is_empty() {
                g.most = size + GLANCE_GROWS;
            }
            g.full = size > g.most;
            g.tree.clone_from(&shot.tree);
        }
        Ok(shot)
    }

    /// A first glance is quick with the index of the last snapshot. It is
    /// only slower without.
    fn begin_with(&self, s: &Space, l: &Limits) {
        let ours = self.space();
        let same = |k: &Known| k.top == self.at.path() && k.limits == Known::limits(l);
        let Some(known) = Known::header(&ours).filter(same) else {
            return;
        };
        let Ok(mut from) = std::fs::File::open(&ours.index) else {
            return;
        };
        let time = from.metadata().and_then(|m| m.modified()).ok();
        let known = Known {
            // It may be a newer index than this says.
            user: None,
            tree: String::new(),
            whole: None,
            private: BTreeMap::new(),
            paths: Paths {
                own: std::fs::read(&ours.paths)
                    .map_or_else(|_| BTreeMap::new(), |b| Paths::read(&b).own),
                ..Paths::default()
            },
            ..known
        };
        if copy_index(&mut from, time, &s.index).is_err() || known.write(s).is_err() {
            let _ = s.forget();
        }
    }

    fn snapshot(&self, s: &Space, l: &Limits) -> Result<(Shot, Known)> {
        if s.until.is_some() && self.is_slow() {
            return Err(Error::Slow);
        }
        let ask = Asked::new(&self.at, s.until)?;
        self.control(s, &ask.config)?;
        let (mut tries, mut fresh) = (0, false);
        loop {
            s.unlock()?;
            // At last it goes without what never holds still.
            let patient = tries < TRIES;
            match self.attempt(s, &ask, l, patient) {
                Ok(done) => return Ok(done),
                Err(Fault::Died(_)) if tries + 1 < 2 * TRIES => {
                    tries += 1;
                    // Git reads what is in the index already as well, when
                    // it was written in the same second.
                    if tries >= TRIES {
                        s.forget()?;
                    }
                }
                // The index names something that is gone: the user removed a
                // secret from their history, say.
                Err(Fault::Refused(_)) if !fresh => {
                    fresh = true;
                    s.forget()?;
                }
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Asks the user's git, with the copy of their index.
    fn theirs(
        &self,
        s: &Space,
        ask: &Asked,
        args: &[&str],
        input: Option<&[u8]>,
    ) -> Result<Said, Fault> {
        let mut c = again(&ask.look);
        c.env("GIT_INDEX_FILE", &s.theirs_index);
        run_until(c, args, input, s.until)
    }

    /// See [`Listed`].
    fn list(&self, s: &Space, ask: &Asked, known: &Known, l: &Limits) -> Result<Listed, Fault> {
        // A copy: a file that is staged between two questions would be in
        // neither answer.
        let user = take_index(&self.at.git_dir()?, known.user, &s.theirs_index)?;
        let git = |args: &[&str]| self.theirs(s, ask, args, None);
        let (tracked, inner) = if known.user == Some(user) {
            (None, known.paths.inner.clone())
        } else {
            let said = git(&["ls-files", "-s", "-z"])?;
            let (files, inner) = parse_stages(&said.out);
            (Some(files), inner)
        };
        let said = if ask.tracked_only {
            None
        } else {
            let args = ["ls-files", "-z", "-o", "--exclude-standard"];
            Some(git(&args)?)
        };
        let (names, complaints) = said.map_or_else(Default::default, |s| (s.out, s.err));
        let top = self.at.path();
        let mut left: Vec<LeftOut> = parse_unreadable(&String::from_utf8_lossy(&complaints))
            .into_iter()
            .map(|path| {
                let time = millis(std::fs::metadata(top.join(&path)).and_then(|m| m.modified()));
                LeftOut::new(path, Why::Unreadable, 0, time)
            })
            .collect();
        let repository = |path: &[u8]| -> Result<LeftOut, Fault> {
            let dir = top.join(file_name(path));
            let name = text(path) + "/";
            let (size, time, whole) = measure(&dir, &self.common, s.until)?;
            if whole {
                return Ok(LeftOut::new(name, Why::Repository, size, time));
            }
            Ok(LeftOut {
                mark: Some(mark_of(&dir, s.until)?),
                ..LeftOut::new(name, Why::LargeRepository, 0, 0)
            })
        };
        if ask.tracked_only {
            left.push(LeftOut::new(".".to_owned(), Why::New, 0, 0));
        }
        for i in &inner {
            let dir = top.join(file_name(i));
            let there = std::fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir())
                && std::fs::read_dir(&dir).is_ok_and(|mut d| d.next().is_some());
            if there {
                left.push(repository(i)?);
            }
        }
        let mut new = Vec::new();
        let names = names.split(|b| *b == 0).filter(|n| !n.is_empty());
        for (i, n) in names.enumerate() {
            if i % STRIDE == 0 && is_up(s.until) {
                return Err(Error::Unfinished.into());
            }
            if self.own_state.as_ref().is_some_and(|s| n.starts_with(s)) {
                continue;
            }
            if let Some(folder) = n.strip_suffix(b"/") {
                left.push(repository(folder)?);
                continue;
            }
            match std::fs::symlink_metadata(top.join(file_name(n))) {
                Ok(m) => new.push(New {
                    path: n.to_vec(),
                    size: if m.is_file() { m.len() } else { 0 },
                    time: millis(m.modified()),
                }),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => left.push(LeftOut::new(text(n), Why::Unreadable, 0, 0)),
            }
        }
        let (new, more) = thin(new, l, || {
            let folders = |files: &mut dyn Iterator<Item = &[u8]>| -> HashSet<Name> {
                files
                    .flat_map(|f| folders_of(f).map(<[u8]>::to_vec).collect::<Vec<_>>())
                    .collect()
            };
            Ok(match &tracked {
                Some(t) => folders(&mut t.iter().map(Vec::as_slice)),
                None => {
                    let out = git(&["ls-files", "-z"])?.out;
                    folders(&mut out.split(|b| *b == 0))
                }
            })
        })?;
        left.extend(more);
        Ok(Listed {
            user,
            tracked,
            inner,
            new,
            left,
        })
    }

    fn attempt(
        &self,
        s: &Space,
        ask: &Asked,
        l: &Limits,
        patient: bool,
    ) -> Result<(Shot, Known), Fault> {
        let top = self.at.path();
        let begun = SystemTime::now();
        let mut known = Known::read(s, top, l)?;
        let (head, head_tree, branch) = ask.head()?;
        let names = |out: &[u8]| -> HashSet<Name> {
            out.split(|b| *b == 0)
                .filter(|n| !n.is_empty())
                .map(<[u8]>::to_vec)
                .collect()
        };
        // Both go through the whole checkout: at the same time.
        let looks = Instant::now();
        let (listed, differs) = std::thread::scope(|t| {
            let listed = t.spawn(|| self.list(s, ask, &known, l));
            // What differs from the last snapshot, by size and time.
            let differs = s.index.is_file().then(|| {
                let args = ["diff-files", "--name-only", "-z", "--ignore-submodules=all"];
                self.ask(s, &args, None)
            });
            let listed = listed.join();
            (
                listed.unwrap_or_else(|e| std::panic::resume_unwind(e)),
                differs,
            )
        });
        let both = listed.and_then(|l| Ok((l, differs.transpose()?)));
        if let Err(Fault::Stop(Error::Unfinished)) = &both {
            self.note_slow(looks, l);
        }
        let (listed, differs) = both?;
        let before = std::mem::take(&mut known.paths);
        let new: HashSet<Name> = listed.new.into_iter().map(|n| n.path).collect();
        // It says so of a file that it cannot look at, and goes on.
        let blind = differs.as_ref().is_some_and(|d| !d.err.is_empty());
        let dirty = differs.map(|d| names(&d.out)).unwrap_or_default();
        // Everything in the index, when it has to be gone through.
        let ours = if (listed.tracked.is_some() || blind) && s.index.is_file() {
            Some(names(&self.ask(s, &["ls-files", "-z"], None)?.out))
        } else {
            None
        };
        let mut remove: BTreeSet<Name> = BTreeSet::new();
        let mut look: BTreeSet<&Name> = BTreeSet::new();
        match &listed.tracked {
            Some(tracked) => {
                let empty = HashSet::new();
                let ours = ours.as_ref().unwrap_or(&empty);
                let wanted =
                    |n: &Name| tracked.contains(n) || new.contains(n) || listed.inner.contains(n);
                remove.extend(ours.iter().filter(|n| !wanted(n)).cloned());
                look.extend(tracked.iter().filter(|n| !ours.contains(*n)));
                look.extend(new.iter().filter(|n| !ours.contains(*n)));
                // Tracked by now: they count as the others do that are.
                look.extend(before.new.iter().filter(|n| tracked.contains(*n)));
            }
            None => {
                remove.extend(before.new.iter().filter(|n| !new.contains(*n)).cloned());
                look.extend(new.iter().filter(|n| !before.new.contains(*n)));
                look.extend(&before.missing);
            }
        }
        look.extend(&listed.inner);
        look.extend(dirty.iter().filter(|n| !remove.contains(*n)));
        if blind {
            look.extend(ours.iter().flatten().filter(|n| !remove.contains(*n)));
        }
        let mut left = listed.left;
        let mut add: Vec<(Name, std::fs::Metadata)> = Vec::new();
        // Of many files only those are opened that git stops at.
        let open = look.len() <= MANY;
        let mut out: HashSet<Name> = HashSet::new();
        let mut folders = HashMap::new();
        for (i, n) in look.into_iter().enumerate() {
            if i % STRIDE == 0 && is_up(s.until) {
                return Err(Error::Unfinished.into());
            }
            match stand(top, n, &mut folders, l.file, open) {
                Stand::In(m) => {
                    add.push((n.clone(), m));
                    continue;
                }
                Stand::Out => {}
                Stand::LeftOut(l) => left.push(l),
            }
            out.insert(n.clone());
        }
        let in_index = |n: &Name| match &ours {
            Some(o) => o.contains(n),
            None => dirty.contains(n),
        };
        remove.extend(out.iter().filter(|n| in_index(n)).cloned());
        // What git has in another form, and how much of it is too much.
        let tracked = |n: &Name| match &listed.tracked {
            Some(t) => t.contains(n),
            None => !new.contains(n) && !listed.inner.contains(n),
        };
        let mut own = before.own.clone();
        own.retain(|n, _| tracked(n) && !out.contains(n));
        for (n, m) in &add {
            if let Some(size) = own.get_mut(n) {
                *size = m.len();
            }
        }
        if listed.tracked.is_some() && !surplus(&own, l.new_bytes).is_empty() {
            // The user has staged some of it since, perhaps.
            let all: Vec<Name> = own.keys().cloned().collect();
            for (n, size) in all.iter().zip(self.sizes_in_git(s, ask, &all)?) {
                if size.is_some() && size == own.get(n).copied() {
                    own.remove(n);
                }
            }
        }
        let mut heavy = surplus(&own, l.new_bytes);
        let in_index = |n: &Name| match &ours {
            Some(o) => o.contains(n),
            None => !before.missing.contains(n),
        };
        remove.extend(heavy.iter().filter(|n| in_index(n)).cloned());
        let new_ones = add.iter().any(|(n, _)| !heavy.contains(n));
        if !remove.is_empty() || new_ones || known.tree.is_empty() {
            // Until this is done, nothing is known of the index but what is
            // counted of it.
            known.user = None;
            known.tree.clear();
            known.paths.own.clone_from(&own);
            known.write(s)?;
            let usual = usual_mode(&s.known);
            for n in &remove {
                known.private.remove(&text(n));
            }
            let around = folders
                .iter()
                .filter_map(|(n, m)| Some((text(n) + "/", m.as_ref()?)));
            for (path, m) in add.iter().map(|(n, m)| (text(n), m)).chain(around) {
                match private_mode(m, usual) {
                    Some(mode) if known.private.len() < MOST_PRIVATE => {
                        known.private.insert(path, mode);
                    }
                    _ => {
                        known.private.remove(&path);
                    }
                }
            }
            known.write(s)?;
            self.take_out(s, &remove)?;
            let mut failed = BTreeSet::new();
            loop {
                // What is asked about on the way can make room, or need it.
                let (later, now): (Vec<_>, Vec<_>) =
                    add.into_iter().partition(|(n, _)| heavy.contains(n));
                add = later;
                let mut skipped = HashSet::new();
                let added = self.add(s, ask, &mut known, &now, l, &tracked, patient, &mut skipped);
                s.date(begun)?;
                for (n, l) in added? {
                    known.paths.own.remove(&n);
                    failed.insert(n);
                    left.push(l);
                }
                let next = surplus(&known.paths.own, l.new_bytes);
                self.take_out(s, &next.difference(&heavy).cloned().collect())?;
                let out = |n: &Name| next.contains(n) || skipped.contains(n);
                add.extend(now.into_iter().filter(|(n, _)| out(n)));
                heavy = next;
                if add.iter().all(|(n, _)| heavy.contains(n)) {
                    break;
                }
            }
            // An earlier version of these may be in it.
            self.take_out(s, &failed)?;
            out.extend(failed);
            let tree = self.ask(s, &["write-tree"], None)?.out;
            s.date(begun)?;
            known.tree = text(tree.trim_ascii());
            known.whole = None;
            own = std::mem::take(&mut known.paths.own);
        }
        left.extend(converted(top, &heavy));
        out.extend(heavy.iter().cloned());
        if !s.lasting || known.whole.is_none() || known.whole != head_tree {
            let brief = Space {
                until: half(s.until),
                ..s.clone()
            };
            match self.make_whole(&brief, head_tree.as_deref(), &known.tree) {
                // Very many staged files. The next snapshot goes on with it;
                // until then the repository has them.
                Err(Fault::Stop(Error::Unfinished)) if !is_up(s.until) => known.whole = None,
                done => {
                    done?;
                    known.whole.clone_from(&head_tree);
                }
            }
        }
        known.paths = Paths {
            missing: match listed.tracked {
                Some(t) => t.into_iter().filter(|n| out.contains(n)).collect(),
                None => {
                    let tracked = |n: &Name| !before.new.contains(n) && !new.contains(n);
                    dirty
                        .into_iter()
                        .chain(ours.into_iter().flatten())
                        .filter(tracked)
                        .chain(before.missing.iter().cloned())
                        .chain(heavy)
                        .filter(|n| out.contains(n) && !listed.inner.contains(n))
                        .collect()
                }
            },
            new: new.into_iter().filter(|n| !out.contains(n)).collect(),
            inner: listed.inner,
            own,
        };
        known.user = Some(listed.user);
        known.write(s)?;
        let shot = Shot {
            tree: known.tree.clone(),
            head,
            branch,
            at: millis(Ok(begun)),
            left_out: tidy(left),
        };
        Ok((shot, known))
    }

    /// Takes files out of the index.
    fn take_out(&self, s: &Space, files: &BTreeSet<Name>) -> Result<(), Fault> {
        if !files.is_empty() {
            let args = ["update-index", "--force-remove", "-z", "--stdin"];
            self.ask(s, &args, Some(&joined(files.iter())))?;
        }
        Ok(())
    }

    /// How large git has these tracked files. (`None`: it does not say. One
    /// with a line end in its name is not asked about.)
    fn sizes_in_git(
        &self,
        s: &Space,
        ask: &Asked,
        files: &[Name],
    ) -> Result<Vec<Option<u64>>, Fault> {
        let asked = |n: &Name| !n.contains(&b'\n');
        let mut list = Vec::new();
        for n in files.iter().filter(|n| asked(n)) {
            list.push(b':');
            list.extend_from_slice(n);
            list.push(b'\n');
        }
        let said = if list.is_empty() {
            Vec::new()
        } else {
            let args = ["cat-file", "--batch-check=%(objectsize)"];
            self.theirs(s, ask, &args, Some(&list))?.out
        };
        let said = String::from_utf8_lossy(&said).into_owned();
        let mut sizes = said.lines().map(|l| l.parse().ok());
        Ok(files
            .iter()
            .map(|n| asked(n).then(|| sizes.next().flatten()).flatten())
            .collect())
    }

    /// Puts files into the index, some at a time; those that cannot be read
    /// after all. Counts those that git does not have as they are here
    /// ([`Paths::own`]), by their sizes, and has `skipped` what is too much.
    #[allow(clippy::too_many_arguments)]
    fn add(
        &self,
        s: &Space,
        ask: &Asked,
        known: &mut Known,
        files: &[(Name, std::fs::Metadata)],
        l: &Limits,
        tracked: &dyn Fn(&Name) -> bool,
        patient: bool,
        skipped: &mut HashSet<Name>,
    ) -> Result<Vec<(Name, LeftOut)>, Fault> {
        let mut left = Vec::new();
        let mut rest = files;
        let (mut most, mut most_bytes) = (BATCH, BATCH_BYTES);
        while !rest.is_empty() {
            let begun = Instant::now();
            let mut bytes = 0u64;
            let some = rest
                .iter()
                .take(most)
                .take_while(|(_, m)| {
                    let first = bytes == 0;
                    bytes = bytes.saturating_add(m.len());
                    first || bytes <= most_bytes
                })
                .count();
            let (batch, after) = rest.split_at(some);
            let own = &mut known.paths.own;
            let asked: Vec<(Name, u64)> = batch
                .iter()
                .filter(|(n, _)| tracked(n))
                .map(|(n, m)| (n.clone(), if m.is_file() { m.len() } else { 0 }))
                .collect();
            let names: Vec<Name> = asked.iter().map(|(n, _)| n.clone()).collect();
            for ((n, size), theirs) in asked.into_iter().zip(self.sizes_in_git(s, ask, &names)?) {
                if size == 0 || theirs == Some(size) {
                    own.remove(&n);
                } else {
                    own.insert(n, size);
                }
            }
            let heavy = surplus(own, l.new_bytes);
            let (fits, out): (Vec<_>, Vec<_>) =
                batch.iter().cloned().partition(|(n, _)| !heavy.contains(n));
            skipped.extend(out.into_iter().map(|(n, _)| n));
            // Before they are in the index: nobody may forget to count them.
            known.write(s)?;
            if !fits.is_empty() {
                self.add_batch(s, &fits, &mut left, patient)?;
            }
            rest = after;
            if begun.elapsed() < BRIEF {
                most *= 2;
                most_bytes = most_bytes.saturating_mul(2);
            }
        }
        Ok(left)
    }

    fn add_batch(
        &self,
        s: &Space,
        files: &[(Name, std::fs::Metadata)],
        left: &mut Vec<(Name, LeftOut)>,
        patient: bool,
    ) -> Result<(), Fault> {
        let args = [
            "update-index",
            "--add",
            "--remove",
            "--replace",
            "-z",
            "--stdin",
        ];
        let unreadable = |n: &Name| {
            let m = std::fs::symlink_metadata(self.at.path().join(file_name(n))).ok();
            let size = m.as_ref().map_or(0, std::fs::Metadata::len);
            let time = m.map_or(0, |m| millis(m.modified()));
            (
                n.clone(),
                LeftOut::new(text(n), Why::Unreadable, size, time),
            )
        };
        // Git says nothing of a file that is written while it reads it.
        let holds_still = |n: &Name, was: &std::fs::Metadata| {
            std::fs::symlink_metadata(self.at.path().join(file_name(n)))
                .is_ok_and(|m| (m.len(), m.modified().ok()) == (was.len(), was.modified().ok()))
        };
        let mut names: Vec<&(Name, std::fs::Metadata)> = files.iter().collect();
        loop {
            let list = joined(names.iter().map(|n| &n.0));
            let before = names.len();
            let mut only = |good: &dyn Fn(&Name, &std::fs::Metadata) -> bool| {
                names.retain(|(n, m)| {
                    let good = good(n, m);
                    if !good {
                        left.push(unreadable(n));
                    }
                    good
                });
                names.len() < before
            };
            match self.ask(s, &args, Some(&list)) {
                Ok(said) => {
                    // A name that git takes for its own folder.
                    let lines: HashSet<&[u8]> = said.err.split(|b| *b == b'\n').collect();
                    if !said.err.is_empty() {
                        only(&|n, _| {
                            !lines.contains([&b"Ignoring path "[..], n].concat().as_slice())
                        });
                    }
                    return Ok(());
                }
                // One bad file stops git: which?
                Err(Fault::Refused(e)) => {
                    if !only(&|n, _| reads(&self.at.path().join(file_name(n)))) {
                        // It is another one by now.
                        return Err(Fault::Died(e));
                    }
                }
                Err(Fault::Died(e)) => {
                    if patient || !only(&holds_still) {
                        return Err(Fault::Died(e));
                    }
                    s.unlock()?;
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Copies what `tree` needs and only the repository's own objects have:
    /// a `git gc` of the user's removes what nothing of theirs names. The
    /// commit they are on names its files; the rest is copied.
    fn make_whole(&self, s: &Space, head_tree: Option<&str>, tree: &str) -> Result<(), Fault> {
        let listed = |args: &[&str]| -> Result<String, Fault> {
            let said = self.ask(s, args, None)?;
            Ok(String::from_utf8_lossy(&said.out).into_owned())
        };
        let mut ids: BTreeSet<String> = BTreeSet::from([tree.to_owned()]);
        let changed = head_tree.and_then(|h| {
            listed(&[
                "diff-tree",
                "-r",
                "-t",
                "--raw",
                "--no-abbrev",
                "-z",
                h,
                tree,
            ])
            .ok()
        });
        if let Some(said) = changed {
            let (files, _) = crate::changes::parse_raw(&said);
            ids.extend(
                files
                    .iter()
                    .filter(|f| !crate::changes::no_file(f.ids[1]))
                    .map(|f| f.ids[1].to_owned()),
            );
        } else {
            // No commit yet, or it is not all here.
            let said = listed(&["ls-tree", "-r", "-t", "-z", tree])?;
            ids.extend(
                said.split('\0')
                    .filter_map(|l| l.split_once('\t')?.0.split(' ').nth(2))
                    .map(str::to_owned),
            );
        }
        ids.retain(|id| !s.has(id));
        if ids.is_empty() {
            return Ok(());
        }
        if s.lasting {
            return self.copy(s, &ids);
        }
        let lost = self.lacking(s, &ids)?;
        if lost.is_empty() {
            Ok(())
        } else {
            Err(Fault::Refused(Error::Invalid(
                "a part of the last snapshot is gone".into(),
            )))
        }
    }

    /// Which of these git does not find.
    fn lacking(&self, s: &Space, ids: &BTreeSet<String>) -> Result<BTreeSet<String>, Fault> {
        let list = lines(ids.iter().map(String::as_str));
        let said = self.ask(s, &["cat-file", "--batch-check"], Some(&list))?;
        Ok(String::from_utf8_lossy(&said.out)
            .lines()
            .filter_map(|l| l.strip_suffix(" missing"))
            .map(str::to_owned)
            .collect())
    }

    /// Copies objects from the repository's into TermOS's.
    fn copy(&self, s: &Space, ids: &BTreeSet<String>) -> Result<(), Fault> {
        let list = lines(ids.iter().map(String::as_str));
        let mut pack = self.git(s);
        pack.args(["pack-objects", "--stdout", "-q", "--window=0"])
            .stdin(given(&list)?)
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut pack = pack.spawn().map_err(WorktreeError::NoGit)?;
        let mut unpack = self.git(s);
        // It writes only what it does not find.
        unpack.env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES");
        if let Some(out) = pack.stdout.take() {
            unpack.stdin(out);
        }
        let unpacked = run_until(unpack, &["unpack-objects", "-q"], None, s.until);
        if unpacked.is_err() {
            let _ = pack.kill();
        }
        let packed = pack.wait().map_err(WorktreeError::NoGit)?;
        // Without the time for it nothing is known of what it reads.
        if !packed.success() && !matches!(unpacked, Err(Fault::Stop(_))) {
            return Err(Fault::Refused(Error::Invalid(
                "git cannot copy a part of the snapshot: it is gone".into(),
            )));
        }
        unpacked.map(|_| ())
    }
}

/// For git's `-z --stdin`.
fn joined<'a>(names: impl Iterator<Item = &'a Name>) -> Vec<u8> {
    let mut out = Vec::new();
    for n in names {
        out.extend_from_slice(n);
        out.push(0);
    }
    out
}

fn lines<'a>(of: impl Iterator<Item = &'a str>) -> Vec<u8> {
    let mut out = String::new();
    for l in of {
        out.push_str(l);
        out.push('\n');
    }
    out.into_bytes()
}

/// Whether a file can be read to its end; one that is gone, or a link, does
/// not stop git.
fn reads(file: &Path) -> bool {
    match std::fs::symlink_metadata(file) {
        Ok(m) if m.is_file() => std::fs::File::open(file)
            .and_then(|f| std::io::copy(&mut f.take(m.len()), &mut std::io::sink()))
            .is_ok(),
        Err(e) => e.kind() != std::io::ErrorKind::PermissionDenied,
        Ok(_) => true,
    }
}

// ---------------------------------------------------------------- comparing

impl Shots {
    /// What changed between two trees. `g`: the glance one of them is from.
    pub fn changes(&self, from: &str, to: &str, g: Option<&Glance>) -> Result<Vec<Change>> {
        Ok(parse_diff_list(&self.raw(
            from,
            to,
            &["-M", "-l400", "--numstat"],
            g,
            None,
        )?))
    }

    /// `git diff-tree --raw` between two trees.
    pub(crate) fn raw(
        &self,
        from: &str,
        to: &str,
        more: &[&str],
        g: Option<&Glance>,
        until: Option<Instant>,
    ) -> Result<String> {
        if !is_id(from) || !is_id(to) {
            return Err(Error::Invalid("no snapshot has this name".into()));
        }
        let mut args = vec!["diff-tree", "-r", "--raw", "--no-abbrev", "-z"];
        args.extend(more);
        args.extend([from, to]);
        let said = run_until(self.reader(g)?.0, &args, None, until).map_err(Error::from)?;
        Ok(String::from_utf8_lossy(&said.out).into_owned())
    }

    /// How one file's content became another; `None`: it is not there on
    /// that side.
    pub fn diff(
        &self,
        from: Option<&str>,
        to: Option<&str>,
        g: Option<&Glance>,
    ) -> Result<Vec<DiffLine>> {
        if from.into_iter().chain(to).any(|id| !is_id(id)) {
            return Err(Error::Invalid("no snapshot has this file".into()));
        }
        let ask = |args: &[&str], most: u64| -> Result<(Vec<u8>, bool)> {
            let c = self.reader(g)?.0;
            Ok(crate::checkout::run_look(c, args, Some(most))?)
        };
        let note = |text: &str| DiffLine::plain(LineKind::Note, text);
        let rest = |most: u64| {
            note(&format!(
                "the rest is not shown: it is longer than {} KiB",
                most / 1024
            ))
        };
        let (Some(from), Some(to)) = (from, to) else {
            let Some((id, kind)) = from
                .map(|f| (f, LineKind::Del))
                .or(to.map(|t| (t, LineKind::Add)))
            else {
                return Ok(Vec::new());
            };
            let (bytes, cut) = ask(&["cat-file", "blob", id], MAX_NEW)?;
            if bytes.iter().take(8000).any(|b| *b == 0) {
                return Ok(vec![note("a binary file")]);
            }
            let mut out: Vec<DiffLine> = String::from_utf8_lossy(&bytes)
                .lines()
                .zip(1u32..)
                .map(|(text, n)| DiffLine {
                    kind,
                    text: text.to_owned(),
                    old: (kind == LineKind::Del).then_some(n),
                    new: (kind == LineKind::Add).then_some(n),
                })
                .collect();
            if cut {
                out.push(rest(MAX_NEW));
            }
            return Ok(out);
        };
        let args = [
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            from,
            to,
        ];
        let (mut bytes, cut) = ask(&args, MAX_DIFF)?;
        if cut {
            let end = bytes.iter().rposition(|b| *b == b'\n').unwrap_or(0);
            bytes.truncate(end);
        }
        let mut out = parse_diff(&String::from_utf8_lossy(&bytes));
        match out.iter().position(|l| l.kind == LineKind::Hunk) {
            // What is before it names the two by their ids alone.
            Some(first) => drop(out.drain(..first)),
            None if out.iter().any(|l| l.text.starts_with("Binary files ")) => {
                out = vec![note("a binary file")];
            }
            None => {}
        }
        if cut {
            out.push(rest(MAX_DIFF));
        }
        Ok(out)
    }

    /// Every file in a tree.
    pub(crate) fn files(&self, tree: &str) -> Result<HashMap<String, Entry>> {
        if !is_id(tree) {
            return Err(Error::Invalid("no snapshot has this name".into()));
        }
        let c = self.reader(None)?.0;
        let said = run(c, &["ls-tree", "-r", "-z", tree], None).map_err(Error::from)?;
        Ok(parse_tree(&String::from_utf8_lossy(&said.out)))
    }

    /// Writes contents into `dir`, a file each. Those that are gone, or are
    /// not what their id says, are not in the answer: whoever can write
    /// into `.git` can put something else under an old id.
    pub(crate) fn contents(
        &self,
        ids: &BTreeSet<String>,
        dir: &Path,
    ) -> Result<HashMap<String, PathBuf>> {
        let mut done = HashMap::new();
        let mut todo: Vec<&String> = ids.iter().filter(|id| is_id(id)).collect();
        while !todo.is_empty() {
            let mut c = self.reader(None)?.0;
            c.args(["cat-file", "--batch"])
                .stdin(given(&lines(todo.iter().map(|s| s.as_str())))?)
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            let mut child = c.spawn().map_err(WorktreeError::NoGit)?;
            let mut read = 0;
            if let Some(out) = child.stdout.take() {
                let mut out = std::io::BufReader::new(out);
                for id in &todo {
                    let file = dir.join(id);
                    match one_content(&mut out, id, &file) {
                        Some(true) => {
                            done.insert((*id).clone(), file);
                        }
                        Some(false) => {}
                        // Git stops at one that is broken.
                        None => break,
                    }
                    read += 1;
                }
            }
            let _ = child.kill();
            let _ = child.wait();
            todo.drain(..(read + 1).min(todo.len()));
        }
        Ok(done)
    }

    /// Makes sure that TermOS's own objects have these; which they do not
    /// have after all.
    pub(crate) fn keep(
        &self,
        _held: &Held,
        ids: &BTreeSet<String>,
        until: Option<Instant>,
    ) -> Result<BTreeSet<String>> {
        let s = Space {
            until,
            ..self.space()
        };
        let lacks = |ids: &BTreeSet<String>| -> BTreeSet<String> {
            ids.iter().filter(|id| !s.has(id)).cloned().collect()
        };
        let mut todo = lacks(ids);
        todo.retain(|id| is_id(id));
        if !todo.is_empty() {
            let lost = self.lacking(&s, &todo).map_err(Error::from)?;
            todo.retain(|id| !lost.contains(id));
        }
        if !todo.is_empty() {
            self.copy(&s, &todo).map_err(Error::from)?;
        }
        Ok(lacks(ids))
    }

    /// Which of these are gone.
    pub(crate) fn lost(&self, ids: &BTreeSet<String>) -> Result<BTreeSet<String>> {
        let (mut lost, known): (BTreeSet<_>, BTreeSet<_>) =
            ids.iter().cloned().partition(|id| !is_id(id));
        if !known.is_empty() {
            let s = self.reader(None)?.1;
            lost.extend(self.lacking(&s, &known).map_err(Error::from)?);
        }
        Ok(lost)
    }

    /// `now` with the lines that made `before` into `after` taken out again,
    /// all three files; `None` when others changed the same lines.
    pub(crate) fn merge(&self, now: &Path, after: &Path, before: &Path) -> Result<Option<Vec<u8>>> {
        let mut c = self.reader(None)?.0;
        c.args(["merge-file", "-p", "-q"])
            .arg(now)
            .arg(after)
            .arg(before);
        match run(c, &[], None) {
            Ok(said) => Ok(Some(said.out)),
            // The number of places that do not fit, or binary files.
            Err(_) => Ok(None),
        }
    }

    /// What was there when a turn began, besides the files in its snapshot.
    pub(crate) fn beside(&self, most: usize, until: Option<Instant>) -> Result<Beside> {
        if until.is_some() && self.is_slow() {
            return Err(Error::Slow);
        }
        let ask = Asked::new(&self.at, until)?;
        if ask.tracked_only {
            return Ok(Beside {
                ignored_cut: true,
                ..Beside::default()
            });
        }
        let list = |args: &[&str], keep: &dyn Fn(&str) -> bool| -> Result<(Vec<String>, bool)> {
            let said = ask.run(args)?;
            let said = String::from_utf8_lossy(&said.out).into_owned();
            let mut names: Vec<String> = Vec::new();
            let mut all: Vec<&str> = said.split('\0').filter(|n| !n.is_empty()).collect();
            all.sort_unstable();
            for n in all.into_iter().filter(|n| keep(n)) {
                // What is in a folder that is listed goes without saying.
                if names
                    .last()
                    .is_some_and(|l| l.ends_with('/') && covers(l, n))
                {
                    continue;
                }
                if names.len() == most {
                    return Ok((names, true));
                }
                names.push(n.to_owned());
            }
            Ok((names, false))
        };
        let how = ["ls-files", "-z", "-o", "--exclude-standard", "--directory"];
        let only_ignored = ignored_by(termos_core::git::version());
        let (ignored, folders) = std::thread::scope(|t| {
            let ignored = t.spawn(|| list(only_ignored, &|_| true));
            let folders = list(&how, &|n| n.ends_with('/'));
            let ignored = ignored.join();
            (
                ignored.unwrap_or_else(|e| std::panic::resume_unwind(e)),
                folders,
            )
        });
        let ((ignored, ignored_cut), (folders, folders_cut)) = (ignored?, folders?);
        Ok(Beside {
            ignored,
            ignored_cut,
            folders,
            folders_cut,
        })
    }

    /// Whether the repository's file system tells `A` from `a`.
    pub(crate) fn ignores_case(&self) -> bool {
        std::fs::read_to_string(self.dir.join("ctl").join("config"))
            .is_ok_and(|c| c.contains("ignorecase = true"))
    }

    /// Whether the executable bit means something here.
    pub(crate) fn knows_programs(&self) -> bool {
        cfg!(unix)
            && !std::fs::read_to_string(self.dir.join("ctl").join("config"))
                .is_ok_and(|c| c.contains("filemode = false"))
    }
}

/// How a git of this version lists every ignored file. Before 2.32 it
/// forgets those in untracked folders when it may name a folder instead of
/// what is in it.
fn ignored_by(version: Option<(u32, u32)>) -> &'static [&'static str] {
    let all = &[
        "ls-files",
        "-z",
        "-o",
        "-i",
        "--exclude-standard",
        "--directory",
    ];
    if version.is_some_and(|v| v >= (2, 32)) {
        all
    } else {
        &all[..all.len() - 1]
    }
}

/// See [`Shots::beside`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Beside {
    /// Ignored files; a folder with nothing else in it ends in `/`.
    pub(crate) ignored: Vec<String>,
    /// There are more than that, or they were not looked at.
    pub(crate) ignored_cut: bool,
    /// Folders without a tracked file, the empty ones too.
    pub(crate) folders: Vec<String>,
    pub(crate) folders_cut: bool,
}

/// Reads one answer of `git cat-file --batch` into `file`: whether it is
/// what `id` says; `None` when there is no answer.
fn one_content(out: &mut impl std::io::BufRead, id: &str, file: &Path) -> Option<bool> {
    let mut head = Vec::new();
    out.take(1000).read_until(b'\n', &mut head).ok()?;
    let head = String::from_utf8_lossy(&head).into_owned();
    let mut cols = head.strip_suffix('\n')?.split(' ');
    let _ = cols.next();
    let kind = cols.next()?;
    let Some(size) = cols.next().and_then(|s| s.parse::<u64>().ok()) else {
        // `ID missing`
        return Some(false);
    };
    let mut to = std::fs::File::create(file).ok()?;
    let from = Tee {
        from: out.by_ref().take(size),
        to: &mut to,
    };
    let is = blob_id(size, from, id).ok()?;
    let mut end = [0u8];
    out.read_exact(&mut end).ok()?;
    Some(kind == "blob" && is == id)
}

/// Writes what is read.
struct Tee<R, W> {
    from: R,
    to: W,
}

impl<R: std::io::Read, W: std::io::Write> std::io::Read for Tee<R, W> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.from.read(buf)?;
        self.to.write_all(&buf[..n])?;
        Ok(n)
    }
}

// ---------------------------------------------------------------- cleaning

impl Shots {
    /// Everything that these trees are made of, and the files among them.
    fn within(&self, s: &Space, roots: &BTreeSet<String>) -> Result<HashSet<String>> {
        let mut roots: BTreeSet<String> = roots.iter().filter(|r| is_id(r)).cloned().collect();
        if roots.is_empty() {
            return Ok(HashSet::new());
        }
        // One that is lost would end the next question without an answer.
        let lost = self.lacking(s, &roots).map_err(Error::from)?;
        roots.retain(|r| !lost.contains(r));
        if roots.is_empty() {
            return Ok(HashSet::new());
        }
        let args = [
            "rev-list",
            "--objects",
            "--no-object-names",
            "--missing=allow-any",
            "--stdin",
        ];
        let list = lines(roots.iter().map(String::as_str));
        let said = self.ask(s, &args, Some(&list)).map_err(Error::from)?;
        Ok(String::from_utf8_lossy(&said.out)
            .lines()
            .map(str::to_owned)
            .collect())
    }

    /// What the last snapshot of each checkout needs. One whose checkout is
    /// gone is forgotten.
    fn last_ones(&self) -> Result<HashSet<String>> {
        let (mut needed, mut trees) = (HashSet::new(), BTreeSet::new());
        let list = std::fs::read_dir(&self.dir).map_err(io_err(&self.dir))?;
        for e in list.flatten() {
            let file = e.file_name().to_string_lossy().into_owned();
            let Some(name) = file.strip_prefix("index-").filter(|n| !n.contains('.')) else {
                continue;
            };
            let s = Space {
                index: e.path(),
                known: self.dir.join(format!("user-{name}.json")),
                paths: self.dir.join(format!("paths-{name}")),
                theirs_index: self.dir.join(format!("copy-{name}")),
                ..self.space()
            };
            let Some(known) = Known::header(&s).filter(|k| k.top.is_dir()) else {
                s.forget()?;
                continue;
            };
            trees.insert(known.tree);
            let said = self
                .ask(&s, &["ls-files", "-s", "-z"], None)
                .map_err(Error::from)?;
            needed.extend(
                String::from_utf8_lossy(&said.out)
                    .split('\0')
                    .filter_map(|l| l.split(' ').nth(1))
                    .map(str::to_owned),
            );
        }
        needed.extend(self.within(&self.space(), &trees)?);
        Ok(needed)
    }

    /// Removes the objects that are older than `age` and that nobody needs:
    /// not what is in `named`, nor what the last snapshot of a checkout
    /// has. When it cannot be told what is needed, nothing goes. How much
    /// both need, in bytes.
    pub(crate) fn sweep(
        &self,
        _held: &Held,
        named: &BTreeSet<String>,
        age: Duration,
    ) -> Result<u64> {
        let last = self.last_ones()?;
        let mut needed = self.within(&self.space(), named)?;
        needed.extend(named.iter().cloned());
        let Some(before) = SystemTime::now().checked_sub(age) else {
            return Ok(0);
        };
        let mut bytes = 0u64;
        for two in std::fs::read_dir(self.objects())
            .into_iter()
            .flatten()
            .flatten()
        {
            let folder = two.file_name().to_string_lossy().into_owned();
            if folder.len() != 2 || !folder.bytes().all(|b| b.is_ascii_hexdigit()) {
                continue;
            }
            for e in std::fs::read_dir(two.path())
                .into_iter()
                .flatten()
                .flatten()
            {
                let Ok(m) = e.metadata() else { continue };
                let rest = e.file_name().to_string_lossy().into_owned();
                let id = format!("{folder}{rest}");
                if last.contains(&id) || needed.contains(&id) {
                    bytes = bytes.saturating_add(m.len());
                    continue;
                }
                // What git did not finish writing has another name.
                let ours = is_id(&id) || rest.starts_with("tmp_obj_");
                if ours && m.modified().is_ok_and(|t| t <= before) {
                    // Through no link: that would be another repository's.
                    // What does not work is tried again in an hour.
                    let path = format!("termos/objects/{folder}/{rest}");
                    if let Ok(Way::To(p)) = Place::reach(&self.common, &path, None) {
                        let _ = p.remove_now();
                    }
                }
            }
        }
        Ok(bytes)
    }
}

/// Every parser of what git says here, for the fuzzer.
#[doc(hidden)]
pub(crate) fn fuzz(bytes: &[u8]) {
    let text = String::from_utf8_lossy(bytes);
    let (files, inner) = parse_stages(bytes);
    assert!(files.iter().chain(&inner).all(|n| !n.contains(&0)));
    let _ = parse_tree(&text);
    assert!(
        parse_unreadable(&text)
            .iter()
            .all(|f| f == "." || f.ends_with('/'))
    );
    // The settings are written as TermOS writes them, whatever is in them.
    let (config, _) = read_settings(&text);
    assert!(
        config
            .lines()
            .all(|l| l.starts_with('[') || l.starts_with('\t'))
    );
    let paths = Paths::read(bytes);
    let again = Paths::read(&paths.write());
    assert_eq!((again.new, again.own), (paths.new, paths.own));
    let files = bytes
        .split(|b| *b == 0)
        .filter(|n| !n.is_empty())
        .map(|n| New {
            path: n.to_vec(),
            size: n.len() as u64 * 1000,
            time: 0,
        })
        .collect();
    let l = Limits {
        file: 100_000,
        new_files: 5,
        new_bytes: 50_000,
        time: None,
    };
    if let Ok((kept, _)) = thin(files, &l, || Ok(HashSet::new())) {
        assert!(kept.len() <= 5 && kept.iter().map(|f| f.size).sum::<u64>() <= 50_000);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::changes::tests::{repo, run as git, write};

    pub(crate) fn shots(own: &Own) -> Shots {
        let state = own.path().with_file_name("state");
        Shots::open(&state, own).expect("opened")
    }

    pub(crate) fn take(s: &Shots) -> Shot {
        s.take(&Limits::default()).expect("a snapshot")
    }

    /// The files in a tree, with their contents.
    pub(crate) fn held(s: &Shots, tree: &str) -> BTreeMap<String, (String, Vec<u8>)> {
        let files = s.files(tree).expect("a tree");
        let dir = private_temp("termos-test-").expect("tempdir");
        let ids = files.values().map(|e| e.id.clone()).collect();
        let there = s.contents(&ids, dir.path()).expect("contents");
        files
            .into_iter()
            .map(|(p, e)| {
                let file = there.get(&e.id).unwrap_or_else(|| panic!("{p} is gone"));
                (p, (e.mode, std::fs::read(file).expect("read")))
            })
            .collect()
    }

    fn left(s: &Shot) -> Vec<(&str, Why)> {
        s.left_out
            .iter()
            .map(|l| (l.path.as_str(), l.why))
            .collect()
    }

    /// Everything in a folder, with its bytes.
    fn everything(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut out = BTreeMap::new();
        let mut todo = vec![dir.to_owned()];
        while let Some(d) = todo.pop() {
            for e in std::fs::read_dir(&d).expect("list").flatten() {
                if e.file_type().expect("type").is_dir() {
                    out.insert(e.path(), Vec::new());
                    todo.push(e.path());
                } else {
                    out.insert(e.path(), std::fs::read(e.path()).unwrap_or_default());
                }
            }
        }
        out
    }

    fn mkdir(top: &Path, name: &str) {
        std::fs::create_dir_all(top.join(name)).expect("mkdir");
    }

    /// Whether this user is one that permissions do not stop.
    #[cfg(unix)]
    fn reads_all(file: &Path) -> bool {
        std::fs::File::open(file).is_ok()
    }

    #[cfg(unix)]
    pub(crate) fn chmod(file: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(file, std::fs::Permissions::from_mode(mode)).expect("chmod");
    }

    /// Line ends, encodings, `$Id$`, Git LFS and filters: git would keep
    /// other bytes for each of these. And it runs programs that the
    /// repository names.
    #[cfg(unix)]
    #[test]
    fn every_byte_is_kept_and_no_program_runs() {
        let (dir, own) = repo();
        let top = own.path();
        let ran = dir.path().join("ran");
        let program = format!("sh -c 'echo x >> {}; tr a b'", ran.display());
        write(
            top,
            ".gitattributes",
            "[attr]mine text eol=crlf\n*.crlf text eol=crlf\n*.lf text eol=lf\n*.id ident\n*.u16 text working-tree-encoding=UTF-16LE\n*.lfs filter=lfs\n*.enc filter=enc\n*.mac mine\n*.bin -diff\n",
        );
        git(top, &["config", "core.autocrlf", "true"]);
        for key in ["filter.enc.clean", "filter.enc.smudge", "filter.lfs.clean"] {
            git(top, &["config", key, &program]);
        }
        git(top, &["config", "filter.enc.required", "true"]);
        git(top, &["config", "core.fsmonitor", &program]);
        let hook = top.join(".git/hooks/post-index-change");
        std::fs::create_dir_all(hook.parent().expect("a folder")).expect("mkdir");
        write(
            top,
            ".git/hooks/post-index-change",
            &format!("#!/bin/sh\n{program}\n"),
        );
        chmod(&hook, 0o755);
        let files: [(&str, &[u8]); 9] = [
            ("a.crlf", b"one\ntwo\r\nthree\n"),
            ("a.lf", b"one\r\ntwo\n"),
            ("a.id", b"$Id: something else $\n"),
            ("a.u16", b"\xff\xfeo\0n\0"),
            ("a.lfs", b"large a\n"),
            ("a.enc", b"a secret\n"),
            ("a.mac", b"x\ny\r\n"),
            ("a.auto", b"x\r\ny\r\n"),
            ("a.bin", b"\0\x01\r\n"),
        ];
        for (name, bytes) in files {
            std::fs::write(top.join(name), bytes).expect("write");
        }
        // One inside, with a program of its own.
        mkdir(top, "inner");
        git(&top.join("inner"), &["init", "-q"]);
        git(&top.join("inner"), &["config", "core.fsmonitor", &program]);
        let s = shots(&own);
        let first = take(&s);
        assert_eq!(left(&first), [("inner/", Why::Repository)]);
        let kept = held(&s, &first.tree);
        for (name, bytes) in files {
            assert_eq!(kept[name].1, bytes, "{name}");
        }
        assert_eq!(kept["a.txt"].1, b"one\ntwo\nthree\n");
        // Once more, with the index of the last one, and for a window.
        std::fs::write(top.join("a.enc"), "another a\n").expect("write");
        let second = take(&s);
        assert_eq!(held(&s, &second.tree)["a.enc"].1, b"another a\n");
        let mut g = Glance::new();
        assert_eq!(s.glance(&mut g).expect("a glance").tree, second.tree);
        s.changes(&first.tree, &second.tree, None).expect("changes");
        assert!(!ran.exists());
    }

    #[test]
    fn the_users_repository_stays_as_it_is() {
        let (dir, own) = repo();
        let top = own.path();
        let s = shots(&own);
        write(top, "a.txt", "one\n2\nthree\n");
        write(top, "new.txt", "new\n");
        let git_dir = top.join(".git");
        let before = everything(&git_dir);
        // A window's look leaves nothing at all.
        let mut g = Glance::new();
        let seen = s.glance(&mut g).expect("a glance");
        write(top, "new.txt", "newer\n");
        s.glance(&mut g).expect("a glance");
        assert_eq!(everything(&git_dir), before);
        write(top, "new.txt", "new\n");
        let shot = take(&s);
        assert_eq!(shot.tree, seen.tree);
        assert_eq!(shot.branch, "main");
        assert_eq!(shot.head, git(top, &["rev-parse", "HEAD"]).trim());
        let ours = git_dir.join("termos");
        let mut after = everything(&git_dir);
        after.retain(|p, _| !p.starts_with(&ours));
        assert_eq!(after, before);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = |p: &Path| std::fs::metadata(p).expect("there").permissions().mode() & 0o777;
            assert_eq!(mode(&ours), 0o700);
            assert_eq!(mode(&ours.join("objects")), 0o700);
        }
        // Nothing of it goes anywhere.
        let to = dir.path().join("mirror.git");
        git(top, &["init", "-q", "--bare", &to.display().to_string()]);
        git(top, &["push", "-q", "--mirror", &to.display().to_string()]);
        let there = git(&to, &["cat-file", "--batch-all-objects", "--batch-check"]);
        assert!(!there.contains(&shot.tree), "{there}");
        assert!(!git(top, &["count-objects", "-v"]).contains("garbage: 1"));
    }

    /// A check passed for some code: the same code must be found again, by
    /// another look at it, whatever was there before.
    #[test]
    fn the_same_files_give_the_same_tree() {
        let (_dir, own) = repo();
        let top = own.path();
        let s = shots(&own);
        let mut g = Glance::new();
        let mut same = |what: &str| -> Shot {
            let kept = take(&s);
            let glance = s.glance(&mut g).expect("a glance");
            let fresh = s.glance(&mut Glance::new()).expect("a glance");
            assert_eq!(kept.id(), glance.id(), "{what}");
            assert_eq!(kept.id(), fresh.id(), "{what}");
            s.space().forget().expect("forgotten");
            let whole = take(&s);
            assert_eq!((&kept.tree, kept.id()), (&whole.tree, whole.id()), "{what}");
            kept
        };
        let clean = same("committed");
        assert_eq!(clean.tree, git(top, &["rev-parse", "HEAD^{tree}"]).trim());
        write(top, ".env", "KEY=1\n");
        write(top, "b.txt", "b\n");
        let with = same("new files");
        assert!(held(&s, &with.tree).contains_key(".env"));
        // Ignored after it was seen once: it is not kept again.
        write(top, ".gitignore", ".env\n");
        let shot = same("ignored now");
        assert!(!held(&s, &shot.tree).contains_key(".env"));
        write(top, ".env", "KEY=2\n");
        assert_eq!(same("an ignored file").tree, shot.tree);
        // But a file that git tracks all the same is.
        git(top, &["add", "-f", ".env"]);
        let shot = same("tracked and ignored");
        assert_eq!(held(&s, &shot.tree)[".env"].1, b"KEY=2\n");
        // Gone and back, staged and not.
        std::fs::remove_file(top.join("a.txt")).expect("remove");
        assert!(!held(&s, &same("gone").tree).contains_key("a.txt"));
        write(top, "a.txt", "back\n");
        assert_eq!(held(&s, &same("back").tree)["a.txt"].1, b"back\n");
        git(top, &["rm", "-q", "--cached", "a.txt"]);
        assert!(held(&s, &same("not tracked").tree).contains_key("a.txt"));
        git(top, &["add", "-N", "b.txt"]);
        assert_eq!(held(&s, &same("intent to add").tree)["b.txt"].1, b"b\n");
        // Git was told not to look.
        git(top, &["update-index", "--assume-unchanged", "src/old.rs"]);
        write(top, "src/old.rs", "changed\n");
        assert_eq!(held(&s, &same("hidden").tree)["src/old.rs"].1, b"changed\n");
        // A folder where a file was, and the other way round.
        std::fs::remove_file(top.join("b.txt")).expect("remove");
        mkdir(top, "b.txt/c");
        write(top, "b.txt/c/d", "d\n");
        std::fs::remove_dir_all(top.join("src")).expect("remove");
        write(top, "src", "a file\n");
        let kept = held(&s, &same("swapped").tree);
        assert!(kept.contains_key("b.txt/c/d") && kept.contains_key("src"));
        assert!(!kept.contains_key("b.txt") && !kept.contains_key("src/old.rs"));
    }

    #[cfg(unix)]
    #[test]
    fn links_programs_and_pipes() {
        let (dir, own) = repo();
        let top = own.path();
        let s = shots(&own);
        let out = dir.path().join("out");
        std::fs::create_dir(&out).expect("mkdir");
        write(&out, "old.rs", "elsewhere\n");
        std::os::unix::fs::symlink("nowhere", top.join("link")).expect("link");
        write(top, "run.sh", "#!/bin/sh\n");
        chmod(&top.join("run.sh"), 0o755);
        let made = Command::new("mkfifo").arg(top.join("pipe")).status();
        assert!(made.expect("mkfifo").success());
        let shot = take(&s);
        let kept = held(&s, &shot.tree);
        assert_eq!(kept["link"], ("120000".into(), b"nowhere".to_vec()));
        assert_eq!(kept["run.sh"].0, "100755");
        assert!(!kept.contains_key("pipe"));
        // A tracked file behind a link is not in the checkout.
        std::fs::remove_dir_all(top.join("src")).expect("remove");
        std::os::unix::fs::symlink(&out, top.join("src")).expect("link");
        let kept = held(&s, &take(&s).tree);
        assert!(!kept.contains_key("src/old.rs"));
        assert_eq!(kept["src"].0, "120000");
        // Names that are not text (macOS has none), or odd.
        use std::os::unix::ffi::OsStrExt as _;
        let odd: &[u8] = if cfg!(target_os = "macos") {
            b" \"x\n"
        } else {
            b"\xff \"x\n"
        };
        let odd = std::ffi::OsStr::from_bytes(odd);
        std::fs::write(top.join(odd), "odd\n").expect("write");
        let shot = take(&s);
        assert_eq!(s.files(&shot.tree).expect("files").len(), kept.len() + 1);
        assert_eq!(take(&s).tree, shot.tree);
    }

    #[test]
    fn what_is_too_much_is_left_out_and_said() {
        let (_dir, own) = repo();
        let top = own.path();
        let s = shots(&own);
        let l = Limits {
            file: 1000,
            ..Limits::default()
        };
        write(top, "large.csv", &"x".repeat(1001));
        write(top, "fits.csv", &"x".repeat(1000));
        mkdir(top, "data/a");
        mkdir(top, "data/b");
        for i in 0..1001 {
            write(top, &format!("data/a/{i}"), "");
        }
        write(top, "data/b/1", "1\n");
        let shot = s.take(&l).expect("a snapshot");
        assert_eq!(
            left(&shot),
            [("data/a/", Why::Many), ("large.csv", Why::Large)]
        );
        assert_eq!(shot.left_out[1].size, 1001);
        let kept = held(&s, &shot.tree);
        assert!(kept.contains_key("fits.csv") && kept.contains_key("data/b/1"));
        // Each change to what is left out makes it other code.
        write(top, "large.csv", &"y".repeat(1002));
        let other = s.take(&l).expect("a snapshot");
        assert_eq!(other.tree, shot.tree);
        assert_ne!(other.id(), shot.id());
        assert_eq!(s.take(&l).expect("a snapshot").id(), other.id());
        write(top, "data/a/5", "5\n");
        assert_ne!(s.take(&l).expect("a snapshot").id(), other.id());
        // A tracked one that grows goes, and comes back.
        write(top, "a.txt", &"x".repeat(5000));
        let grown = s.take(&l).expect("a snapshot");
        assert!(left(&grown).contains(&("a.txt", Why::Large)));
        assert!(!held(&s, &grown.tree).contains_key("a.txt"));
        assert_eq!(s.take(&l).expect("a snapshot").id(), grown.id());
        write(top, "a.txt", "small\n");
        let small = s.take(&l).expect("a snapshot");
        assert_eq!(held(&s, &small.tree)["a.txt"].1, b"small\n");
        // With another limit it is another snapshot.
        assert_eq!(left(&take(&s)), [("data/a/", Why::Many)]);
    }

    #[test]
    fn the_largest_new_folders_go_first() {
        let new = |path: String, size: u64| New {
            path: path.into_bytes(),
            size,
            time: 1,
        };
        let l = Limits {
            file: 100,
            new_files: 30,
            new_bytes: 1000,
            time: None,
        };
        let tracked = || Ok(HashSet::from([b"src".to_vec()]));
        let names = |f: &[LeftOut]| f.iter().map(|l| l.path.clone()).collect::<Vec<_>>();
        let many =
            |dir: &'static str, n: usize, size| (0..n).map(move |i| new(format!("{dir}{i}"), size));
        let files: Vec<New> = many("a/b/", 20, 1)
            .chain(many("c/", 5, 1))
            .chain(many("src/", 10, 1))
            .collect();
        let (kept, left) = thin(files, &l, tracked).expect("thinned");
        assert_eq!((kept.len(), names(&left)), (15, vec!["a/".to_owned()]));
        let files: Vec<New> = many("", 12, 90)
            .chain(many("src/x/", 9, 10))
            .chain([new("huge".into(), 101)])
            .collect();
        let (kept, left) = thin(files, &l, tracked).expect("thinned");
        assert_eq!(
            (kept.len(), names(&left)),
            (9, vec!["huge".into(), ".".into()])
        );
        assert!(left[1].covers("anything/at/all"));
        // Nobody is asked for the tracked folders when it all fits.
        let few = many("a/", 30, 1).collect();
        let none = || Err(Error::Unfinished);
        assert_eq!(thin(few, &l, none).expect("fits").0.len(), 30);
    }

    /// A snapshot that is out of time goes on where it stopped.
    #[test]
    fn a_slow_snapshot_goes_on_at_the_next_one() {
        let (_dir, own) = repo();
        let top = own.path();
        mkdir(top, "many");
        // Reading these takes much longer than listing them.
        let count = 300;
        let mut n = 1u32;
        for i in 0..count {
            let mut bytes = Vec::new();
            while bytes.len() < 60_000 {
                n = n.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                bytes.extend(n.to_le_bytes());
            }
            std::fs::write(top.join(format!("many/{i}")), bytes).expect("write");
        }
        let s = shots(&own);
        let l = |time| Limits {
            time: Some(time),
            ..Limits::default()
        };
        assert!(matches!(s.take(&l(Duration::ZERO)), Err(Error::Unfinished)));
        let mut time = Duration::from_millis(5);
        let shot = loop {
            match s.take(&l(time)) {
                Ok(shot) => break shot,
                // The machine was busy while it listed them.
                Err(Error::Slow) => std::fs::remove_file(s.slow_note()).expect("remove"),
                Err(e) => assert!(matches!(e, Error::Unfinished), "{e}"),
            }
            // What is done is not thrown away by cleaning either.
            let held_ = s.lock(None).expect("the lock");
            s.sweep(&held_, &BTreeSet::new(), Duration::ZERO)
                .expect("clean");
            time = time * 5 / 4;
        };
        assert!(time > Duration::from_millis(5));
        assert_eq!(s.files(&shot.tree).expect("files").len(), count + 2);
        assert_eq!(shot.id(), take(&shots(&own)).id());
        // Somebody else is at work.
        let held_ = s.lock(None).expect("the lock");
        assert!(matches!(s.take(&l(Duration::ZERO)), Err(Error::Busy)));
        drop(held_);
        assert_eq!(take(&s).tree, shot.tree);
    }

    /// Agents wait for it: where even the names of the files take too long,
    /// they do not wait at each prompt.
    #[test]
    fn a_checkout_that_took_too_long_is_left_alone_for_an_hour() {
        let (_dir, own) = repo();
        let s = shots(&own);
        let first = take(&s);
        let l = Limits {
            time: Some(Duration::from_secs(20)),
            ..Limits::default()
        };
        let ago = |secs| Instant::now().checked_sub(Duration::from_secs(secs));
        // Something else had most of the time.
        s.note_slow(ago(5).expect("a time"), &l);
        assert_eq!(s.take(&l).expect("a snapshot").tree, first.tree);
        s.note_slow(ago(15).expect("a time"), &l);
        assert!(matches!(s.take(&l), Err(Error::Slow)));
        // Who has the time looks all the same.
        assert_eq!(take(&s).tree, first.tree);
        let old = std::fs::File::options().write(true).open(s.slow_note());
        old.and_then(|f| f.set_modified(SystemTime::now() - REST))
            .expect("older");
        assert_eq!(s.take(&l).expect("a snapshot").tree, first.tree);
        // The first look of all does not count.
        std::fs::remove_file(s.slow_note()).expect("remove");
        let little = Limits {
            time: Some(Duration::ZERO),
            ..l
        };
        assert!(s.warm_up(&little).is_err() && !s.is_slow());
    }

    /// Git LFS keeps a line in place of each file: TermOS keeps the file, so
    /// there has to be a limit.
    #[cfg(unix)]
    #[test]
    fn what_git_keeps_in_another_form_has_a_limit() {
        let (_dir, own) = repo();
        let top = own.path();
        git(top, &["config", "filter.short.clean", "head -c 10"]);
        write(top, ".gitattributes", "*.lfs filter=short\n");
        mkdir(top, "art");
        let sizes = [500, 900, 400, 100, 700];
        for (i, size) in sizes.iter().enumerate() {
            write(top, &format!("art/{i}.lfs"), &format!("{i}").repeat(*size));
        }
        // As git has them, however large they are.
        write(top, "plain", &"p".repeat(5000));
        git(top, &["add", "-A"]);
        git(top, &["commit", "-q", "-m", "art"]);
        let l = Limits {
            new_bytes: 1000,
            ..Limits::default()
        };
        let s = shots(&own);
        // The same as one that knows nothing of the last.
        let same = |what: &str| {
            let shot = s.take(&l).expect("a snapshot");
            assert_eq!(s.take(&l).expect("again").id(), shot.id(), "{what}");
            let state = tempfile::tempdir().expect("tempdir");
            let new = Shots::open(state.path(), &own).expect("opened");
            let fresh = new.take(&l).expect("a snapshot");
            assert_eq!((&fresh.tree, fresh.id()), (&shot.tree, shot.id()), "{what}");
            let kept = held(&s, &shot.tree);
            assert!(kept["plain"].1.len() >= 5000, "{what}");
            let kept = kept.into_keys().filter(|n| n.starts_with("art/"));
            (kept.collect::<Vec<_>>(), shot)
        };
        let (kept, shot) = same("first");
        // The smallest: 100, 400 and 500 bytes.
        assert_eq!(kept, ["art/0.lfs", "art/2.lfs", "art/3.lfs"]);
        assert_eq!(
            left(&shot),
            [("art/1.lfs", Why::Converted), ("art/4.lfs", Why::Converted)]
        );
        assert_eq!(shot.left_out[0].size, 900);
        let has = |text: String| {
            let id = blob_id(text.len() as u64, text.as_bytes(), &shot.tree).expect("an id");
            loose(&s.objects(), &id).exists()
        };
        assert!(
            has("0".repeat(500)) && !has("1".repeat(900)),
            "not even copied"
        );
        // A change of what is left out is other code.
        write(top, "art/1.lfs", &"x".repeat(901));
        let (_, other) = same("changed");
        assert_eq!(other.tree, shot.tree);
        assert_ne!(other.id(), shot.id());
        // One grows and has to go, one that went has room again.
        write(top, "art/3.lfs", &"3".repeat(800));
        assert_eq!(same("grown").0, ["art/0.lfs", "art/2.lfs"]);
        std::fs::remove_file(top.join("art/0.lfs")).expect("remove");
        write(top, "art/2.lfs", "small\n");
        assert_eq!(same("smaller").0, ["art/2.lfs", "art/4.lfs"]);
        // What the user edited counts until git has it.
        write(top, "plain", &"q".repeat(5001));
        let s_ = s.take(&l).expect("a snapshot");
        assert!(left(&s_).contains(&("plain", Why::Converted)));
        git(top, &["add", "plain"]);
        assert_eq!(same("staged").0, ["art/2.lfs", "art/4.lfs"]);
        // A new file counts as one until it is staged.
        write(top, "art/5.lfs", &"5".repeat(600));
        assert_eq!(same("new").0, ["art/2.lfs", "art/4.lfs", "art/5.lfs"]);
        git(top, &["add", "art/5.lfs"]);
        assert_eq!(same("new, staged").0, ["art/2.lfs", "art/5.lfs"]);
    }

    /// Thousands of them, with the folder in the place of each.
    #[test]
    fn very_many_left_out_files_are_said_by_their_folders() {
        let dir = tempfile::tempdir().expect("tempdir");
        let some = |n: usize| -> BTreeSet<Name> {
            (0..n)
                .map(|i| format!("a/b/{i}").into_bytes())
                .chain([b"top".to_vec()])
                .collect()
        };
        assert_eq!(converted(dir.path(), &some(3)).len(), 4);
        let many = converted(dir.path(), &some(FOLDER_FILES));
        let names: Vec<_> = many.iter().map(|l| l.path.as_str()).collect();
        assert_eq!(names, ["a/b/", "top"]);
    }

    #[cfg(unix)]
    #[test]
    fn what_cannot_be_read_is_left_out_and_said() {
        let (_dir, own) = repo();
        let top = own.path();
        let s = shots(&own);
        write(top, "db", "closed\n");
        mkdir(top, "volume");
        write(top, "volume/file", "closed\n");
        chmod(&top.join("db"), 0);
        chmod(&top.join("volume"), 0);
        if reads_all(&top.join("db")) {
            return; // root
        }
        let shot = take(&s);
        assert_eq!(
            left(&shot),
            [("db", Why::Unreadable), ("volume/", Why::Unreadable)]
        );
        assert!(held(&s, &shot.tree).contains_key("a.txt"));
        assert_eq!(take(&s).id(), shot.id());
        // Among so many files that they are not opened first.
        mkdir(top, "many");
        for i in 0..MANY + 10 {
            write(top, &format!("many/{i}"), "");
        }
        git(top, &["add", "many"]);
        chmod(&top.join("many/7"), 0);
        s.space().forget().expect("forgotten");
        let shot = take(&s);
        assert_eq!(left(&shot).len(), 3, "{:?}", shot.left_out);
        assert_eq!(s.files(&shot.tree).expect("files").len(), MANY + 11);
        assert_eq!(take(&s).id(), shot.id());
        // One that was read before.
        chmod(&top.join("a.txt"), 0);
        chmod(&top.join("src"), 0);
        let shot = take(&s);
        assert!(
            left(&shot).contains(&("a.txt", Why::Unreadable)),
            "{shot:?}"
        );
        assert!(
            !s.files(&shot.tree)
                .expect("files")
                .contains_key("src/old.rs")
        );
        let seen = s.glance(&mut Glance::new()).expect("a glance");
        assert_eq!((seen.tree, seen.left_out), (shot.tree, shot.left_out));
        for (f, m) in [
            ("volume", 0o755),
            ("src", 0o755),
            ("db", 0o644),
            ("a.txt", 0o644),
        ] {
            chmod(&top.join(f), m);
        }
        assert_eq!(left(&take(&s)), [("many/7", Why::Unreadable)]);
        chmod(&top.join("many/7"), 0o644);
    }

    /// The names in a folder can be read, but nothing in it can be looked at.
    #[cfg(unix)]
    #[test]
    fn files_that_cannot_be_looked_at_are_said() {
        let (_dir, own) = repo();
        let top = own.path();
        mkdir(top, "half");
        write(top, "half/file", "closed\n");
        chmod(&top.join("half"), 0o444);
        if reads_all(&top.join("half/file")) {
            return; // root
        }
        let s = shots(&own);
        let shot = take(&s);
        chmod(&top.join("half"), 0o755);
        assert_eq!(left(&shot), [("half/", Why::Unreadable)]);
        assert!(left(&take(&s)).is_empty());
    }

    /// What only the user's stash named is gone after their `git gc`.
    #[test]
    fn a_snapshot_outlives_the_users_gc() {
        let (_dir, own) = repo();
        let top = own.path();
        let s = shots(&own);
        write(top, "src/old.rs", "edited\n");
        git(top, &["stash", "-q"]);
        git(top, &["stash", "pop", "-q"]);
        write(top, "staged.txt", "only staged\n");
        git(top, &["add", "staged.txt"]);
        let shot = take(&s);
        let before = held(&s, &shot.tree);
        git(top, &["reset", "-q", "--hard"]);
        git(top, &["reflog", "expire", "--expire=now", "--all"]);
        git(top, &["gc", "-q", "--prune=now"]);
        assert_eq!(held(&s, &shot.tree), before);
        take(&s);
    }

    /// That is no object that is gone, for which the index would be begun
    /// anew.
    #[test]
    fn a_copy_that_there_is_no_time_for_says_so() {
        let (_dir, own) = repo();
        let top = own.path();
        // More than a pipe holds.
        let lines: String = (0u64..200_000).map(|i| format!("{}\n", i * i)).collect();
        write(top, "large", &lines);
        git(top, &["add", "large"]);
        let ids = BTreeSet::from([git(top, &["rev-parse", ":large"]).trim().to_owned()]);
        let s = shots(&own);
        s.control(&s.space(), "").expect("a control folder");
        let brief = Space {
            until: Some(Instant::now()),
            ..s.space()
        };
        let done = s.copy(&brief, &ids);
        assert!(
            matches!(done, Err(Fault::Stop(Error::Unfinished))),
            "{done:?}"
        );
    }

    /// The usual way to get a secret out of the history: the index of the
    /// last snapshot then names something that is gone.
    #[test]
    fn a_secret_taken_out_of_the_history_stops_nothing() {
        for deep in [false, true] {
            let (_dir, own) = repo();
            let top = own.path();
            let s = shots(&own);
            write(top, "src/key", "secret\n");
            write(top, "more", "more\n");
            git(top, &["add", "-A"]);
            git(top, &["commit", "-q", "-m", "oops"]);
            if deep {
                write(top, "a.txt", "changed\n");
            }
            let mut g = Glance::new();
            s.glance(&mut g).expect("a glance");
            take(&s);
            git(top, &["rm", "-q", "--cached", "src/key"]);
            git(top, &["commit", "-q", "--amend", "-m", "better"]);
            git(top, &["reflog", "expire", "--expire=now", "--all"]);
            git(top, &["gc", "-q", "--prune=now"]);
            let shot = take(&s);
            assert_eq!(held(&s, &shot.tree)["src/key"].1, b"secret\n");
            assert_eq!(take(&s).tree, shot.tree);
            let seen = s.glance(&mut g).expect("a glance");
            assert_eq!(seen.tree, shot.tree);
            s.changes(&shot.tree, &seen.tree, Some(&g)).expect("whole");
        }
    }

    /// A shell that TermOS was started from, or a hook of git's, has
    /// settings for git: only those that say where the user's are count.
    #[test]
    fn the_environment_changes_nothing() {
        const INNER: &str = "TERMOS_TEST_GIT_ENVIRONMENT";
        if std::env::var_os(INNER).is_none() {
            // Once more, with such an environment.
            let dir = tempfile::tempdir().expect("tempdir");
            let settings = dir.path().join("settings");
            let list = dir.path().join("ignored").display().to_string();
            write(dir.path(), "ignored", "*.mine\n");
            let name = settings.display().to_string();
            git(
                dir.path(),
                &["config", "--file", &name, "core.excludesFile", &list],
            );
            let out = Command::new(std::env::current_exe().expect("this test"))
                .args([
                    "--exact",
                    "snapshots::tests::the_environment_changes_nothing",
                ])
                .env(INNER, "1")
                .env("GIT_TRACE", "1")
                .env("GIT_CONFIG_COUNT", "1")
                .env("GIT_CONFIG_KEY_0", "status.showUntrackedFiles")
                .env("GIT_CONFIG_VALUE_0", "no")
                .env("GIT_CONFIG_GLOBAL", &settings)
                .output()
                .expect("started");
            let said = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success() && said.contains("1 passed"), "{said}");
            return;
        }
        let (_dir, own) = repo();
        write(own.path(), "new", "new\n");
        write(own.path(), "x.mine", "the user's\n");
        let s = shots(&own);
        let shot = take(&s);
        assert!(shot.left_out.is_empty(), "{:?}", shot.left_out);
        let kept = held(&s, &shot.tree);
        assert!(kept.contains_key("new") && !kept.contains_key("x.mine"));
    }

    /// The user does not want untracked files looked at: a home folder kept
    /// in git, with its keys.
    #[test]
    fn only_tracked_files_when_the_user_says_so() {
        let (_dir, own) = repo();
        let top = own.path();
        git(top, &["config", "status.showUntrackedFiles", "no"]);
        write(top, "id_ed25519", "a key\n");
        write(top, "a.txt", "changed\n");
        let s = shots(&own);
        let shot = take(&s);
        // A check of this says nothing about the others.
        assert_eq!(left(&shot), [(".", Why::New)]);
        let kept = held(&s, &shot.tree);
        assert_eq!(kept.keys().collect::<Vec<_>>(), ["a.txt", "src/old.rs"]);
        assert_eq!(kept["a.txt"].1, b"changed\n");
        let beside = s.beside(10, None);
        assert!(beside.expect("beside").ignored_cut);
    }

    #[test]
    fn a_lock_that_was_left_stops_nothing() {
        let (_dir, own) = repo();
        let s = shots(&own);
        let first = take(&s);
        let lock = s.dir().join(format!("index-{}.lock", s.name));
        std::fs::write(&lock, "").expect("write");
        write(own.path(), "a.txt", "changed\n");
        assert_ne!(take(&s).tree, first.tree);
        assert!(!lock.exists());
    }

    /// Git dies of a file that becomes shorter while it is read. (Windows
    /// does not let anybody shorten it.)
    #[cfg(unix)]
    #[test]
    fn files_that_shrink_stop_nothing() {
        let (_dir, own) = repo();
        let top = own.path().to_owned();
        let s = shots(&own);
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (done, file) = (stop.clone(), top.join("log"));
        let writer = std::thread::spawn(move || {
            let f = std::fs::File::create(&file).expect("create");
            while !done.load(std::sync::atomic::Ordering::Relaxed) {
                f.set_len(8_000_000).expect("longer");
                std::thread::sleep(Duration::from_millis(5));
                f.set_len(10).expect("shorter");
            }
        });
        for _ in 0..10 {
            take(&s);
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        writer.join().expect("joined");
        // It took its turn, or was left out: the next one has it.
        write(&top, "log", "the end\n");
        assert_eq!(held(&s, &take(&s).tree)["log"].1, b"the end\n");
    }

    /// See [`Space::date`].
    #[test]
    fn the_index_is_as_old_as_its_snapshot() {
        let (_dir, own) = repo();
        let s = shots(&own);
        for text in ["one\n", "two\n"] {
            write(own.path(), "a.txt", text);
            let shot = take(&s);
            let index = std::fs::metadata(s.space().index);
            assert_eq!(millis(index.and_then(|m| m.modified())), shot.at);
        }
    }

    /// The program that takes a snapshot is ended in the middle of it (a CLI
    /// gives its hooks only some seconds), at any moment.
    #[test]
    fn a_snapshot_that_was_cut_short_is_not_taken_for_the_last_one() {
        const TOP: &str = "TERMOS_TEST_CUT_SHORT";
        if let Some(top) = std::env::var_os(TOP) {
            let s = shots(&Own::find(Path::new(&top)).expect("a checkout"));
            println!("begins");
            take(&s);
            return;
        }
        let (_dir, own) = repo();
        let top = own.path();
        let s = shots(&own);
        take(&s);
        for i in 0..20 {
            write(top, "a.txt", &format!("{i}\n"));
            let mut other = Command::new(std::env::current_exe().expect("this test"))
                .args(["--exact", "--nocapture"])
                .arg(
                    "snapshots::tests::a_snapshot_that_was_cut_short_is_not_taken_for_the_last_one",
                )
                .env(TOP, top)
                .stdout(Stdio::piped())
                .spawn()
                .expect("started");
            let said = std::io::BufReader::new(other.stdout.take().expect("piped"));
            let mut said = said.lines().map_while(Result::ok);
            assert!(said.any(|l| l.contains("begins")));
            std::thread::sleep(Duration::from_millis(5 + i * 7 % 40));
            other.kill().expect("ended");
            other.wait().expect("ended");
            let shot = take(&s);
            let real = s.glance(&mut Glance::new()).expect("a glance");
            assert_eq!(shot.tree, real.tree, "{i}");
        }
    }

    /// Staged between two of git's lists, a file would be in neither.
    #[test]
    fn a_file_that_is_being_staged_is_not_missed() {
        let (_dir, own) = repo();
        let top = own.path();
        for i in 0..40 {
            write(top, &format!("f{i}"), &format!("{i}\n"));
        }
        let s = shots(&own);
        let whole = take(&s).tree;
        std::thread::scope(|t| {
            let staging = t.spawn(|| {
                for i in 0..40 {
                    git(top, &["add", &format!("f{i}")]);
                }
            });
            while !staging.is_finished() {
                assert_eq!(take(&s).tree, whole);
            }
        });
    }

    /// A home folder that is a repository has TermOS's own files in it.
    #[test]
    fn termos_own_files_are_not_in_it() {
        let (_dir, own) = repo();
        let state = own.path().join("state/termos");
        let s = Shots::open(&state, &own).expect("opened");
        let shot = take(&s);
        assert!(state.join("turns").is_dir());
        assert_eq!(take(&s).id(), shot.id());
        assert_eq!(s.files(&shot.tree).expect("files").len(), 2);
        assert_eq!(
            s.glance(&mut Glance::new()).expect("a glance").id(),
            shot.id()
        );
    }

    #[test]
    fn two_at_once_wait_for_each_other() {
        let (_dir, own) = repo();
        for i in 0..200 {
            write(own.path(), &format!("f{i}"), &format!("{i}\n"));
        }
        let trees: Vec<String> = std::thread::scope(|t| {
            let all: Vec<_> = (0..4)
                .map(|_| t.spawn(|| take(&shots(&own)).tree))
                .collect();
            all.into_iter().map(|j| j.join().expect("joined")).collect()
        });
        assert!(trees.iter().all(|t| *t == trees[0]));
    }

    #[test]
    fn other_kinds_of_repositories() {
        // No commit yet, and git's longer ids.
        for format in ["sha1", "sha256"] {
            let dir = tempfile::tempdir().expect("tempdir");
            // A name with git's separator and a quote in it.
            let name = if cfg!(windows) { "a;b" } else { "a:b \"c\\" };
            let top = dir.path().join(name);
            std::fs::create_dir(&top).expect("mkdir");
            git(
                &top,
                &[
                    "init",
                    "-q",
                    "-b",
                    "main",
                    &format!("--object-format={format}"),
                ],
            );
            let own = Own::find(&top).expect("a checkout");
            let s = shots(&own);
            let empty = take(&s);
            assert_eq!((empty.head.as_str(), empty.branch.as_str()), ("", "main"));
            assert!(held(&s, &empty.tree).is_empty());
            write(&top, "a", "a\n");
            git(&top, &["add", "a"]);
            let shot = take(&s);
            let own_id = git(&top, &["write-tree"]);
            assert_eq!(shot.tree, own_id.trim());
            // It has all of it, also what git had already.
            std::fs::remove_dir_all(top.join(".git/objects")).expect("remove");
            mkdir(&top, ".git/objects");
            assert_eq!(held(&s, &shot.tree)["a"].1, b"a\n");
            assert_eq!(take(&s).tree, shot.tree);
        }
    }

    #[test]
    fn a_linked_worktree_has_its_own() {
        let (dir, own) = repo();
        let top = own.path();
        git(top, &["config", "core.autocrlf", "false"]);
        let there = dir.path().join("fix");
        let to = there.display().to_string();
        git(top, &["worktree", "add", "-q", "-b", "fix", &to]);
        let linked = Own::find(&there).expect("a checkout");
        let (a, b) = (shots(&own), shots(&linked));
        assert_eq!(a.objects(), b.objects());
        write(&there, "a.txt", "there\n");
        let (here, other) = (take(&a), take(&b));
        assert_eq!(other.branch, "fix");
        assert_eq!(held(&a, &here.tree)["a.txt"].1, b"one\ntwo\nthree\n");
        assert_eq!(held(&b, &other.tree)["a.txt"].1, b"there\n");
        // The same code in both is the same.
        write(&there, "a.txt", "one\ntwo\nthree\n");
        assert_eq!(take(&b).id(), here.id());
        // One inside the main checkout is named, and what is done there is
        // not a change here.
        git(top, &["worktree", "add", "-q", "-b", "in", "wt/in"]);
        let shot = take(&a);
        assert_eq!(left(&shot), [("wt/in/", Why::Repository)]);
        write(&top.join("wt/in"), "a.txt", "changed\n");
        assert_eq!(take(&a).id(), shot.id());
        // The checkout is gone: so is what is known of it.
        git(top, &["worktree", "remove", "--force", &to]);
        assert!(b.space().index.exists());
        let held = a.lock(None).expect("the lock");
        a.sweep(&held, &BTreeSet::new(), Duration::ZERO)
            .expect("clean");
        assert!(!b.space().index.exists() && a.space().index.exists());
    }

    #[test]
    fn submodules_are_named_and_a_change_in_one_is_other_code() {
        let (dir, own) = repo();
        let top = own.path();
        let lib = dir.path().join("lib");
        mkdir(&lib, "");
        git(&lib, &["init", "-q", "-b", "main"]);
        git(&lib, &["config", "user.name", "Fixture"]);
        git(&lib, &["config", "user.email", "fixture@example.com"]);
        git(&lib, &["config", "commit.gpgsign", "false"]);
        write(&lib, "l.txt", "1\n");
        git(&lib, &["add", "-A"]);
        git(&lib, &["commit", "-q", "-m", "lib"]);
        let from = lib.display().to_string();
        git(
            top,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                &from,
                "lib",
            ],
        );
        let s = shots(&own);
        let shot = take(&s);
        assert_eq!(left(&shot), [("lib/", Why::Repository)]);
        assert_eq!(take(&s).id(), shot.id());
        write(top, "lib/l.txt", "one more\n");
        let other = take(&s);
        assert_eq!(other.tree, shot.tree);
        assert_ne!(other.id(), shot.id());
        // One that is too large to look at has the same id as long as nothing
        // was done in it: a check of this code stays one of this code.
        let lib = top.join("lib");
        for d in ["x", "y"] {
            mkdir(&lib, d);
            for i in 0..=MOST_INSIDE / 2 {
                std::fs::File::create(lib.join(format!("{d}/{i}"))).expect("create");
            }
        }
        let large = take(&s);
        assert_eq!(left(&large), [("lib/", Why::LargeRepository)]);
        assert_eq!(take(&s).id(), large.id());
        assert_eq!(
            s.glance(&mut Glance::new()).expect("a glance").id(),
            large.id()
        );
        git(&lib, &["add", "x/1"]);
        let staged = take(&s);
        assert_ne!(staged.id(), large.id());
        for (key, value) in [("name", "Fixture"), ("email", "fixture@example.com")] {
            git(&lib, &["config", &format!("user.{key}"), value]);
        }
        git(&lib, &["commit", "-q", "--no-gpg-sign", "-m", "more"]);
        assert_ne!(take(&s).id(), staged.id());
    }

    #[test]
    fn changes_and_diffs_between_snapshots() {
        let (_dir, own) = repo();
        let top = own.path();
        write(top, ".gitattributes", "*.lock -diff\n*.txt diff=x\n");
        write(top, "a.lock", "1\n2\n");
        std::fs::write(top.join("pic"), b"\0\x01").expect("write");
        let s = shots(&own);
        let before = take(&s);
        write(top, "a.lock", "1\n3\n");
        write(top, "a.txt", "one\nthree\n");
        std::fs::write(top.join("pic"), b"\0\x02").expect("write");
        std::fs::rename(top.join("src/old.rs"), top.join("src/new.rs")).expect("rename");
        write(top, "n", "n\n");
        let after = take(&s);
        let list = s.changes(&before.tree, &after.tree, None).expect("changes");
        let rows: Vec<_> = list
            .iter()
            .map(|c| (c.path.as_str(), c.status, c.added, c.removed))
            .collect();
        assert_eq!(
            rows,
            [
                // The repository calls it binary; it is not.
                ("a.lock", 'M', Some(1), Some(1)),
                ("a.txt", 'M', Some(0), Some(1)),
                ("n", 'A', Some(1), Some(0)),
                ("pic", 'M', None, None),
                ("src/new.rs", 'R', Some(0), Some(0)),
            ]
        );
        let ids = |t: &str, p: &str| s.files(t).expect("files").remove(p).map(|e| e.id);
        let diff = |p: &str| {
            let (a, b) = (ids(&before.tree, p), ids(&after.tree, p));
            s.diff(a.as_deref(), b.as_deref(), None).expect("a diff")
        };
        let lines = |d: &[DiffLine], k: LineKind| -> Vec<String> {
            let of = d.iter().filter(|l| l.kind == k);
            of.map(|l| l.text.clone()).collect()
        };
        let d = diff("a.lock");
        assert_eq!(lines(&d, LineKind::Del), ["2"]);
        assert_eq!(lines(&d, LineKind::Add), ["3"]);
        assert_eq!(lines(&diff("pic"), LineKind::Note), ["a binary file"]);
        assert_eq!(lines(&diff("n"), LineKind::Add), ["n"]);
        let gone = diff("src/old.rs");
        assert_eq!(lines(&gone, LineKind::Del).len(), 6);
        assert_eq!((gone[1].old, gone[1].new), (Some(2), None));
        assert!(s.diff(None, None, None).expect("nothing").is_empty());
        // What only a window has seen.
        write(top, "a.txt", "seen\n");
        let mut g = Glance::new();
        let seen = s.glance(&mut g).expect("a glance");
        let list = s
            .changes(&after.tree, &seen.tree, Some(&g))
            .expect("changes");
        assert_eq!(list.len(), 1);
        assert!(s.changes(&after.tree, &seen.tree, None).is_err());
        assert!(s.changes("--output=x", &seen.tree, Some(&g)).is_err());
        assert!(s.diff(Some("-h"), None, None).is_err());
    }

    /// The user, or a tool that cleans `.git`, removes TermOS's folder.
    #[test]
    fn a_snapshot_is_whole_after_its_objects_were_removed() {
        let (_dir, own) = repo();
        let top = own.path();
        write(top, "a.txt", "changed\n");
        write(top, "src/new.rs", "new\n");
        let s = shots(&own);
        let mut g = Glance::new();
        s.glance(&mut g).expect("a glance");
        let shot = take(&s);
        let kept = held(&s, &shot.tree);
        s.glance(&mut g).expect("a glance");
        std::fs::remove_dir_all(top.join(".git/termos")).expect("remove");
        let again = take(&s);
        assert_eq!(again.tree, shot.tree);
        assert_eq!(held(&s, &again.tree), kept);
    }

    /// A window looks for days, and something writes a log all the time.
    #[test]
    fn a_window_does_not_fill_the_disk() {
        let (_dir, own) = repo();
        let s = shots(&own);
        let first = take(&s).tree;
        let mut g = Glance::new();
        let mut last = Vec::new();
        for i in 0..30u32 {
            // Nothing git could make smaller.
            let mut n = u64::from(i) + 1;
            let noise: Vec<u8> = std::iter::repeat_with(|| {
                n = n.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                n.to_be_bytes()
            })
            .take(100_000)
            .flatten()
            .collect();
            std::fs::write(own.path().join("log"), &noise).expect("write");
            let shot = s.glance(&mut g).expect("a glance");
            g.most = 4_000_000;
            assert!(s.changes(&first, &shot.tree, Some(&g)).is_ok());
            last = noise;
        }
        let shot = s.glance(&mut g).expect("a glance");
        let dir = g.dir.as_ref().expect("a folder").path();
        let bytes: usize = everything(dir).values().map(Vec::len).sum();
        assert!(bytes < 6_000_000, "{bytes}");
        let files = run(
            s.reader(Some(&g)).expect("git").0,
            &["cat-file", "blob", &format!("{}:log", shot.tree)],
            None,
        );
        assert!(files.expect("the file").out == last);
    }

    /// Whoever can write into `.git` can put something else under an id.
    #[test]
    fn an_object_that_is_not_what_it_says_is_not_used() {
        let (dir, own) = repo();
        let top = own.path();
        let s = shots(&own);
        write(top, "x", "good\n");
        write(top, "y", "evil\n");
        write(top, "z", "after\n");
        let shot = take(&s);
        let files = s.files(&shot.tree).expect("files");
        let at = |p: &str| loose(&s.objects(), &files[p].id);
        std::fs::remove_file(at("x")).expect("remove");
        std::fs::copy(at("y"), at("x")).expect("copy");
        std::fs::remove_file(at("y")).expect("remove");
        std::fs::write(at("y"), "no object at all").expect("write");
        let ids = files.values().map(|e| e.id.clone()).collect();
        let to = dir.path().join("contents");
        std::fs::create_dir(&to).expect("mkdir");
        let there = s.contents(&ids, &to).expect("contents");
        let has = |p: &str| there.contains_key(&files[p].id);
        assert_eq!(
            [has("x"), has("y"), has("z"), has("a.txt")],
            [false, false, true, true]
        );
    }

    #[test]
    fn what_git_says_is_read() {
        let list = b"100644 aa 0\ta b\x00160000 bb 0\tlib\x00100755 cc 1\tm\x00100755 dd 2\tm\0";
        let (files, inner) = parse_stages(list);
        assert_eq!(files, HashSet::from([b"a b".to_vec(), b"m".to_vec()]));
        assert_eq!(inner, [b"lib".to_vec()]);
        let said = "warning: could not open directory 'a': b/': Permission denied\n";
        assert_eq!(parse_unreadable(said), BTreeSet::from(["a': b/".into()]));
        let said = "warning: unable to access 'a/b/.gitignore': Permission denied\n";
        assert_eq!(parse_unreadable(said), BTreeSet::from(["a/b/".into()]));
        let said = "warning: unable to access '.gitignore': Permission denied\n";
        assert_eq!(parse_unreadable(said), BTreeSet::from([".".into()]));
        assert_eq!(
            parse_unreadable("something\n"),
            BTreeSet::from([".".into()])
        );
        assert!(parse_unreadable("").is_empty());
        let said = "core.filemode\nfalse\0core.symlinks\0extensions.objectformat\nsha256\0status.showuntrackedfiles\nno\0";
        let (config, tracked_only) = read_settings(said);
        assert!(
            config.contains("\tfilemode = false\n\tsymlinks = true\n"),
            "{config}"
        );
        assert!(config.ends_with("[extensions]\n\tobjectformat = sha256\n"));
        assert!(tracked_only && !read_settings("status.showuntrackedfiles\nall\0").1);
        // Found with git 2.26 and 2.31: they do not name all of them.
        let by_folder = |v| ignored_by(v).contains(&"--directory");
        assert!(by_folder(Some((2, 32))) && !by_folder(Some((2, 31))) && !by_folder(None));
        assert!(covers("a/", "a/b") && covers("a", "a") && covers(".", "x"));
        assert!(!covers("a/", "ab") && !covers("a/b", "a"));
    }

    /// What somebody does in a checkout between two snapshots.
    #[derive(Debug, Clone)]
    enum Do {
        Write(usize, u8),
        Large(usize),
        Remove(usize),
        Folder(usize),
        Link(usize, usize),
        Program(usize, bool),
        Rename(usize, usize),
        Ignore(usize),
        Git(usize, usize),
        /// One of the folders becomes a repository, or is none any more.
        Inner(usize, bool),
        Many(usize),
    }

    const PATHS: [&str; 8] = [
        "a.txt",
        "b",
        "src",
        "src/old.rs",
        "src/x.log",
        "d",
        "d/e",
        "d/e/f",
    ];

    fn does() -> impl proptest::strategy::Strategy<Value = Do> {
        use proptest::prelude::*;
        let p = || 0..PATHS.len();
        prop_oneof![
            8 => (p(), 0u8..4).prop_map(|(p, n)| Do::Write(p, n)),
            1 => p().prop_map(Do::Large),
            2 => p().prop_map(Do::Remove),
            2 => p().prop_map(Do::Folder),
            1 => (p(), p()).prop_map(|(a, b)| Do::Link(a, b)),
            1 => (p(), any::<bool>()).prop_map(|(p, x)| Do::Program(p, x)),
            2 => (p(), p()).prop_map(|(a, b)| Do::Rename(a, b)),
            2 => (0usize..5).prop_map(Do::Ignore),
            6 => (0usize..9, p()).prop_map(|(c, p)| Do::Git(c, p)),
            1 => (p(), any::<bool>()).prop_map(|(p, on)| Do::Inner(p, on)),
            1 => p().prop_map(Do::Many),
        ]
    }

    /// Most of it can fail: then nothing is done.
    fn act(top: &Path, what: &Do) {
        let at = |i: usize| top.join(PATHS[i]);
        let _ = match what {
            Do::Write(p, n) => std::fs::write(at(*p), format!("{n}\n")),
            Do::Large(p) => {
                std::fs::File::create(at(*p)).and_then(|f| f.set_len(Limits::default().file + 1))
            }
            Do::Remove(p) if at(*p).is_dir() && !at(*p).is_symlink() => {
                std::fs::remove_dir_all(at(*p))
            }
            Do::Remove(p) => std::fs::remove_file(at(*p)),
            Do::Folder(p) => std::fs::create_dir_all(at(*p)),
            Do::Link(p, to) => {
                let (at, to) = (at(*p), at(*to));
                #[cfg(unix)]
                let done = std::os::unix::fs::symlink(to, at);
                // Everybody may make these.
                #[cfg(not(unix))]
                let done = std::fs::hard_link(to, at);
                done
            }
            Do::Program(p, on) => {
                let (at, mode) = (at(*p), if *on { 0o755 } else { 0o644 });
                #[cfg(unix)]
                if at.is_file() {
                    chmod(&at, mode);
                }
                #[cfg(not(unix))]
                let _ = (at, mode);
                Ok(())
            }
            Do::Rename(a, b) => std::fs::rename(at(*a), at(*b)),
            Do::Ignore(i) => std::fs::write(
                top.join(".gitignore"),
                ["", "*.log\n", "d\n", "d/e/\nb\n", "src\n!src/old.rs\n"][*i],
            ),
            Do::Git(c, p) => {
                let p = PATHS[*p];
                let args: &[&str] = match c {
                    0 => &["add", "-A"],
                    1 => &["add", p],
                    2 => &["add", "-f", p],
                    3 => &["rm", "-r", "-q", "-f", "--cached", p],
                    4 => &["commit", "-q", "-a", "-m", "x"],
                    5 => &["stash", "-q", "-u"],
                    6 => &["stash", "pop", "-q"],
                    7 => &["checkout", "-q", "-f", "--", p],
                    _ => &["reset", "-q", "--hard", "HEAD"],
                };
                let git = Command::new("git").arg("-C").arg(top).args(args).output();
                git.map(|_| ())
            }
            Do::Inner(p, true) => {
                let git = Command::new("git")
                    .args(["init", "-q"])
                    .arg(at(*p))
                    .output();
                git.map(|_| ())
            }
            Do::Inner(p, false) => std::fs::remove_dir_all(at(*p).join(".git")),
            Do::Many(p) => (0..=FOLDER_FILES)
                .try_for_each(|i| std::fs::write(at(*p).join(format!("m{i}")), "")),
        };
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig {
            cases: std::env::var("PROPTEST_CASES")
                .map_or(if cfg!(windows) { 3 } else { 15 }, |n| n.parse().expect("a number")),
            failure_persistence: None,
            ..Default::default()
        })]

        /// Whatever was done between them, a snapshot has the files as they
        /// are, and says the same as one that knows nothing of the last.
        #[test]
        fn a_snapshot_depends_on_nothing_before_it(
            all in proptest::collection::vec((does(), 0u8..4), 1..25)
        ) {
            use proptest::prelude::*;
            let (dir, own) = repo();
            let top = own.path();
            let s = shots(&own);
            let mut g = Glance::new();
            for (i, (what, look)) in all.iter().enumerate() {
                act(top, what);
                if *look == 0 && i + 1 < all.len() {
                    continue;
                }
                let kept = take(&s);
                if *look > 1 || i + 1 == all.len() {
                    let seen = s.glance(&mut g).expect("a glance");
                    prop_assert_eq!((&seen.tree, &seen.left_out), (&kept.tree, &kept.left_out));
                    let state = dir.path().join(format!("state{i}"));
                    let new = Shots::open(&state, &own).expect("opened");
                    let fresh = new.glance(&mut Glance::new()).expect("a glance");
                    prop_assert_eq!((&fresh.tree, &fresh.left_out), (&kept.tree, &kept.left_out));
                }
                // Each file there is in it, or it is said or ignored.
                let files = held(&s, &kept.tree);
                for (path, (mode, bytes)) in &files {
                    let at = top.join(path);
                    if mode == "120000" {
                        let to = std::fs::read_link(&at).expect("a link");
                        prop_assert_eq!(to.as_os_str().as_encoded_bytes(), &bytes[..]);
                    } else {
                        prop_assert_eq!(&std::fs::read(&at).expect("a file"), bytes, "{}", path);
                    }
                }
                let listed = git(top, &["ls-files", "-z", "-c", "-o", "--exclude-standard"]);
                for path in listed.split('\0').filter(|p| !p.is_empty() && !p.ends_with('/')) {
                    let at = top.join(path);
                    let mut folders = HashMap::new();
                    let there = at.symlink_metadata().is_ok_and(|m| !m.is_dir())
                        && folders_of(path.as_bytes()).all(|f| real_folder(top, f, &mut folders));
                    let said = kept.left_out.iter().any(|l| l.covers(path));
                    prop_assert!(!there || said || files.contains_key(path), "{path}");
                }
            }
        }
    }

    /// With numbers: `cargo test -p termos-devkit how_long -- --ignored
    /// --nocapture`, in the checkout that `TERMOS_REPO` names.
    #[test]
    #[ignore = "measures"]
    fn how_long_it_takes() {
        let top = PathBuf::from(std::env::var_os("TERMOS_REPO").expect("a checkout"));
        let own = Own::find(&top).expect("a checkout");
        let state = tempfile::tempdir().expect("tempdir");
        let s = Shots::open(state.path(), &own).expect("opened");
        let timed = |what: &str, f: &mut dyn FnMut() -> Shot| {
            let t = Instant::now();
            let shot = f();
            println!(
                "{what}: {:?} ({} left out)",
                t.elapsed(),
                shot.left_out.len()
            );
        };
        timed("a first glance, nothing kept", &mut || {
            s.glance(&mut Glance::new()).expect("a glance")
        });
        timed("first", &mut || take(&s));
        timed("unchanged", &mut || take(&s));
        timed("unchanged", &mut || take(&s));
        let files = own.git(&["ls-files"]).expect("files");
        let edit = |n: usize| {
            for f in files.lines().step_by(files.lines().count() / 10 + 1) {
                std::fs::write(top.join(f), format!("edit {n} of {f}\n")).expect("write");
            }
        };
        edit(1);
        timed("10 edits", &mut || take(&s));
        let mut g = Glance::new();
        timed("a first glance", &mut || {
            s.glance(&mut g).expect("a glance")
        });
        timed("the next", &mut || s.glance(&mut g).expect("a glance"));
        edit(2);
        timed("10 edits, a glance", &mut || {
            s.glance(&mut g).expect("a glance")
        });
        // A prompt, the agent's answer, and taking that back.
        let t = crate::turns::Turns::open(state.path(), &own).expect("opened");
        let who = crate::turns::Who {
            conversation: Some("c".into()),
            ..Default::default()
        };
        let l = Limits::default();
        let shot = |what: &str, f: &mut dyn FnMut()| {
            timed(what, &mut || {
                f();
                Shot {
                    tree: String::new(),
                    head: String::new(),
                    branch: String::new(),
                    at: 0,
                    left_out: Vec::new(),
                }
            });
        };
        shot("a turn begins", &mut || {
            t.begin(&who, &l).expect("begun");
        });
        edit(3);
        let mut done = None;
        shot("and ends", &mut || {
            done = t.end(Some("c"), &l).expect("ended");
        });
        let done = done.expect("changed");
        let mut plan = None;
        shot("a plan", &mut || plan = t.plan(&done, None).ok());
        let plan = plan.expect("a plan");
        shot("undo", &mut || {
            let u = t.undo(&plan, &BTreeSet::new()).expect("undone");
            assert_eq!(u.done.len(), done.files.len());
        });
    }
}
