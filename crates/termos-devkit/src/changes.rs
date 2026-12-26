// SPDX-License-Identifier: GPL-3.0-or-later
//! What changed in a checkout (M12a, D-139): the files, each with its
//! lines added and removed, against a worktree's base, the last commit or
//! a branch, and a file's diff as numbered lines.
//!
//! A look is `git status` and one `git diff`, on a copy of git's index
//! ([`IndexCopy`]) and without a program of the folder's own
//! ([`Checkout::look`]); the diff only when something moved since the last
//! one. Large repositories and files are cut, and what was left out is
//! said.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{Hash as _, Hasher as _};
use std::io::Read as _;
use std::path::Path;
use std::process::Stdio;
use std::time::SystemTime;

use crate::checkout::{Checkout, IndexCopy, IndexId, feed, look_text, run_look};
use crate::worktrees::{NO_INNER, Result, Worktree, WorktreeError};

/// The most files listed.
const MAX_FILES: usize = 3000;
/// The most of a file's diff shown.
pub(crate) const MAX_DIFF: u64 = 2 * 1024 * 1024;
/// The most of a new file read to show or count it.
pub(crate) const MAX_NEW: u64 = 512 * 1024;
/// The most read of new files, to count their lines, in one look.
const MAX_COUNTED: u64 = 32 * 1024 * 1024;
/// Larger files are not compared line by line: git needs several times
/// their size for that.
const TOO_LARGE: u64 = 8 * 1024 * 1024;
/// The largest file whose content says whether it changed; a larger one is
/// known by its size and time.
const MAX_HASHED: u64 = 64 * 1024 * 1024;
/// For every look. Git LFS writes a copy of a changed file into the
/// repository each time it is asked, so it is not: such a file is compared
/// with the pointer git keeps for it.
const LIMITS: [&str; 14] = [
    "-c",
    "core.bigFileThreshold=8m",
    // Among more files that have another name and content only exact
    // copies are found.
    "-c",
    "diff.renameLimit=400",
    "-c",
    "core.splitIndex=false",
    "-c",
    "filter.lfs.clean=",
    "-c",
    "filter.lfs.smudge=",
    "-c",
    "filter.lfs.process=",
    "-c",
    "filter.lfs.required=false",
];

/// What a checkout is compared with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Since {
    /// The last commit: what is not committed.
    LastCommit,
    /// Where it left this branch.
    Branch(String),
    /// The same for a worktree's base, with the commit it started from in
    /// case that branch is gone.
    Base { branch: String, commit: String },
    /// How the files were when the last agent's turn began (D-141).
    LastTurn,
}

/// A changed file.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Change {
    pub path: String,
    /// Where a renamed file was.
    pub old_path: Option<String>,
    /// `A`dded, `M`odified, `D`eleted, `R`enamed, `U`nmerged, `?`
    /// untracked, …
    pub status: char,
    /// Lines added and removed (`None`: binary, or not counted).
    pub added: Option<u32>,
    pub removed: Option<u32>,
    /// Git's id of what it is compared with; empty for a new file.
    pub old: String,
    /// Another one when the file may have changed since the last look.
    pub stamp: u64,
    /// Git was told not to look at it (`git update-index
    /// --assume-unchanged`, `--skip-worktree`): it does not say so itself,
    /// and a commit leaves it out.
    pub hidden: bool,
    /// It is a link to another repository's commit.
    pub link: bool,
    /// Git's id of what it is now, where that is in git; empty for a file
    /// that is only on disk.
    pub new: String,
}

impl Change {
    /// A repository somebody made in the checkout: git names it as a folder.
    /// What is in it is for its own commits.
    pub fn is_repository(&self) -> bool {
        self.status == '?' && self.path.ends_with('/')
    }

    /// Whether a commit of everything has it.
    pub fn goes_in(&self) -> bool {
        !self.hidden && !self.is_repository()
    }
}

/// What changed in a checkout.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Changes {
    pub files: Vec<Change>,
    /// Changed files that are not listed: there are too many.
    pub left_out: usize,
    /// Commits on its branch that the base does not have, and the other
    /// way round. None against the last commit.
    pub ahead: u32,
    pub behind: u32,
    /// Edits (or untracked files) not committed yet.
    pub uncommitted: bool,
    /// The files that differ from what is staged of them, but for those a
    /// commit leaves out ([`Change::hidden`]); new files count.
    pub unstaged: BTreeSet<String>,
    /// The branch it is on (`None`: on none, or without a commit yet).
    pub branch: Option<String>,
    /// Where the diff starts.
    pub merge_base: String,
    /// The folder has filters of its own, which did not run.
    pub filters_aside: bool,
    /// It has repositories inside, which are not looked into.
    pub submodules: bool,
    /// Why the lines are not counted, when git could not.
    pub uncounted: Option<String>,
    /// Compared with where an agent's turn began: whose, and when (Unix
    /// milliseconds).
    pub turn: Option<(String, i64)>,
    /// What a turn's snapshots leave out and what is another one now, each
    /// with the reason.
    pub not_compared: Vec<String>,
}

impl Changes {
    pub fn added(&self) -> u32 {
        self.files
            .iter()
            .filter_map(|f| f.added)
            .fold(0, u32::saturating_add)
    }
    pub fn removed(&self) -> u32 {
        self.files
            .iter()
            .filter_map(|f| f.removed)
            .fold(0, u32::saturating_add)
    }
}

/// What a look remembers for the next one.
#[derive(Debug, Default)]
pub struct Cache {
    index: Option<IndexCopy>,
    /// See [`Change::hidden`].
    hidden: std::collections::HashSet<String>,
    /// The last look, and what it was made of.
    last: Option<(Seen, Changes)>,
    /// The files that git's status names and that look did not list, each
    /// with its [`on_disk_stamp`]: they were what they are where it starts.
    /// The status is the same when one is edited once more.
    unlisted: Vec<(String, Option<u64>)>,
    /// See [`Self::state`]; and the copy of the index then.
    moved: u64,
    index_was: Option<IndexId>,
    start: Option<Start>,
    /// The lines of new files, by path, each with its [`Change::stamp`].
    lines: HashMap<String, (u64, Option<u32>)>,
    /// The hashes of Git LFS's files, by path, each with its size and time.
    hashes: HashMap<String, (u64, String)>,
}

impl Cache {
    /// Whether nothing was written while the last look compared: its numbers
    /// are those of the files as they are.
    pub fn settled(&self) -> bool {
        self.last.is_some()
    }

    /// The same number as after an earlier look when nothing in the checkout
    /// was written between the two, as far as git and the files' times say.
    /// `None` when something was just being written.
    pub fn state(&self) -> Option<u64> {
        self.settled().then_some(self.moved)
    }

    /// Whether git has written its index anew since this was asked last.
    fn index_moved(&mut self) -> bool {
        let id = self.index.as_ref().and_then(IndexCopy::id);
        std::mem::replace(&mut self.index_was, id) != id
    }

    /// The copy of git's index that looks work on, once there was one.
    pub fn index_file(&self) -> Option<std::path::PathBuf> {
        self.index.as_ref().map(IndexCopy::file)
    }

    /// Brings the copy up to date.
    fn take_index<C: Checkout + ?Sized>(&mut self, at: &C) -> Result<std::path::PathBuf> {
        let index = match &mut self.index {
            Some(i) => i,
            none => none.insert(IndexCopy::new()?),
        };
        let file = index.file();
        if index.take(&at.git_dir()?)? {
            self.hidden = unhide(at, &file)?;
        }
        Ok(file)
    }
}

/// Has the index in `file` forget which files git was told not to look at;
/// their names.
fn unhide<C: Checkout + ?Sized>(at: &C, file: &Path) -> Result<std::collections::HashSet<String>> {
    let git = || -> Result<_> {
        let (mut c, _) = at.look()?;
        c.env("GIT_INDEX_FILE", file);
        Ok(c)
    };
    let (list, _) = run_look(git()?, &["ls-files", "-v", "-z"], None)?;
    // `H PATH`; in lower case when it is assumed to be unchanged, `S` when
    // it is left out of the working tree (a sparse checkout), unless it is
    // there all the same.
    let there = |p: &[u8]| {
        std::fs::symlink_metadata(at.path().join(String::from_utf8_lossy(p).as_ref())).is_ok()
    };
    let (mut assumed, mut skipped) = (Vec::new(), Vec::new());
    let mut names = std::collections::HashSet::new();
    for l in list.split(|b| *b == 0).filter(|l| l.len() > 2) {
        let path = &l[2..];
        let skip = l[0].eq_ignore_ascii_case(&b'S');
        if (skip && !there(path)) || (!skip && !l[0].is_ascii_lowercase()) {
            continue;
        }
        names.insert(String::from_utf8_lossy(path).into_owned());
        for (on, list) in [
            (l[0].is_ascii_lowercase(), &mut assumed),
            (skip, &mut skipped),
        ] {
            if on {
                list.extend_from_slice(path);
                list.push(0);
            }
        }
    }
    for (flag, paths) in [
        ("--no-assume-unchanged", assumed),
        ("--no-skip-worktree", skipped),
    ] {
        if !paths.is_empty() {
            feed(git()?, &["update-index", flag, "-z", "--stdin"], paths)?;
        }
    }
    Ok(names)
}

/// As long as this stays the same, so do the changes.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Seen {
    status: String,
    start: String,
    ahead: u32,
    behind: u32,
}

/// Where a branch left its base.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Start {
    head: String,
    tip: String,
    commit: String,
    ahead: u32,
    behind: u32,
}

// ---------------------------------------------------------------- git's lists

/// `git status --porcelain=v2 -z --branch`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct Status {
    /// The last commit (`None`: there is none yet).
    head: Option<String>,
    branch: Option<String>,
    /// Tracked files that differ from the last commit, staged or not.
    tracked: Vec<Tracked>,
    unmerged: Vec<String>,
    untracked: Vec<String>,
}

/// A tracked file in git's status.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct Tracked {
    path: String,
    /// What is staged differs from the last commit.
    staged: bool,
    /// The file differs from what is staged.
    edited: bool,
    /// Git's id of what is staged.
    blob: String,
}

/// `1 XY SUB MODE MODE MODE ID ID PATH`; `2` has one field more.
fn parse_tracked(rest: &str, fields: usize) -> Option<Tracked> {
    let mut cols = rest.splitn(fields + 1, ' ');
    let mut xy = cols.next()?.chars();
    let (x, y) = (xy.next()?, xy.next()?);
    let blob = cols.nth(5)?.to_owned();
    Some(Tracked {
        staged: x != '.',
        edited: y != '.',
        blob,
        path: cols.nth(fields - 7)?.to_owned(),
    })
}

fn parse_status(text: &str) -> Status {
    let mut s = Status::default();
    let mut parts = text.split('\0');
    while let Some(line) = parts.next() {
        let Some((kind, rest)) = line.split_once(' ') else {
            continue;
        };
        // The path follows this many fields.
        let path = |fields: usize| rest.splitn(fields + 1, ' ').nth(fields).map(str::to_owned);
        match kind {
            "#" => match rest.split_once(' ') {
                Some(("branch.oid", id)) if id != "(initial)" => s.head = Some(id.to_owned()),
                Some(("branch.head", b)) if b != "(detached)" => s.branch = Some(b.to_owned()),
                _ => {}
            },
            "1" => s.tracked.extend(parse_tracked(rest, 7)),
            "2" => {
                s.tracked.extend(parse_tracked(rest, 8));
                // Where it was.
                parts.next();
            }
            "u" => s.unmerged.extend(path(9)),
            "?" => s.untracked.push(rest.to_owned()),
            _ => {}
        }
    }
    s
}

/// A file in git's `--raw` list; of a new or deleted one, the mode and the
/// id on the side where it is not are zeros.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Raw<'a> {
    pub(crate) modes: [&'a str; 2],
    pub(crate) ids: [&'a str; 2],
    pub(crate) status: char,
    pub(crate) old_path: Option<&'a str>,
    pub(crate) path: &'a str,
}

/// A file's lines added and removed (`None`: binary).
pub(crate) type Lines<'a> = (&'a str, Option<u32>, Option<u32>);

/// `--raw --no-abbrev --numstat -z`: the files, then their lines.
pub(crate) fn parse_raw(text: &str) -> (Vec<Raw<'_>>, Vec<Lines<'_>>) {
    let (mut files, mut lines) = (Vec::new(), Vec::new());
    let mut parts = text.split('\0').peekable();
    while let Some(head) = parts.next_if(|p| p.starts_with(':')) {
        // `:MODE MODE ID ID STATUS`, then the path, or the old and the new.
        let mut cols = head[1..].split(' ');
        let mut col = || cols.next().unwrap_or_default();
        let (modes, ids) = ([col(), col()], [col(), col()]);
        let status = col().chars().next().unwrap_or('M');
        let first = parts.next().unwrap_or_default();
        let (old_path, path) = if matches!(status, 'R' | 'C') {
            (Some(first), parts.next().unwrap_or_default())
        } else {
            (None, first)
        };
        files.push(Raw {
            modes,
            ids,
            status,
            old_path,
            path,
        });
    }
    // `ADDED\tREMOVED\tPATH`, or for a rename `A\tR\t`, the old, the new.
    while let Some(head) = parts.next() {
        let mut cols = head.splitn(3, '\t');
        let (Some(a), Some(r), Some(p)) = (cols.next(), cols.next(), cols.next()) else {
            continue;
        };
        let path = if p.is_empty() {
            parts.next();
            parts.next().unwrap_or_default()
        } else {
            p
        };
        lines.push((path, a.parse().ok(), r.parse().ok()));
    }
    (files, lines)
}

/// Whether it is the id git writes where there is no file.
pub(crate) fn no_file(id: &str) -> bool {
    id.bytes().all(|b| b == b'0')
}

/// [`parse_raw`] as a list of changes.
pub(crate) fn parse_diff_list(text: &str) -> Vec<Change> {
    let mut files: Vec<Change> = Vec::new();
    let mut at: HashMap<&str, usize> = HashMap::new();
    let (raw, lines) = parse_raw(text);
    for r in raw {
        let [old, new] = r.ids.map(|id| if no_file(id) { "" } else { id });
        // An unmerged file comes twice, once without its content.
        if let Some(i) = at.get(r.path) {
            if r.status != 'U' {
                files[*i].old = old.to_owned();
                files[*i].new = new.to_owned();
            }
            continue;
        }
        at.insert(r.path, files.len());
        files.push(Change {
            path: r.path.to_owned(),
            old_path: r.old_path.map(str::to_owned),
            status: r.status,
            link: r.modes[1] == "160000",
            old: old.to_owned(),
            new: new.to_owned(),
            ..Change::default()
        });
    }
    for (path, added, removed) in lines {
        if let Some(f) = at.get(path).and_then(|i| files.get_mut(*i)) {
            f.added = added;
            f.removed = removed;
        }
    }
    files
}

// ---------------------------------------------------------------- a look

/// What a file on disk is, without following a link: an agent can make one
/// that leads to a device that never ends.
enum OnDisk {
    Text(Vec<String>),
    Link(String),
    /// Binary, large, a folder, or gone.
    Other(&'static str),
}

fn on_disk(path: &Path) -> OnDisk {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return OnDisk::Other("it is gone");
    };
    if meta.is_symlink() {
        return std::fs::read_link(path).map_or(OnDisk::Other("a link"), |to| {
            OnDisk::Link(to.to_string_lossy().into_owned())
        });
    }
    if meta.is_dir() {
        return OnDisk::Other("a repository of its own: TermOS does not look into it");
    }
    if !meta.is_file() {
        return OnDisk::Other("not a file");
    }
    if meta.len() > MAX_NEW {
        return OnDisk::Other("a new file, too large to show");
    }
    let mut bytes = Vec::new();
    let read = std::fs::File::open(path).and_then(|f| f.take(MAX_NEW).read_to_end(&mut bytes));
    if read.is_err() {
        return OnDisk::Other("it cannot be read");
    }
    if bytes.iter().take(8000).any(|&b| b == 0) {
        return OnDisk::Other("a new binary file");
    }
    OnDisk::Text(
        String::from_utf8_lossy(&bytes)
            .lines()
            .map(str::to_owned)
            .collect(),
    )
}

/// How many lines a new file has.
fn lines_of(path: &Path, left: &mut u64) -> Option<u32> {
    let size = std::fs::symlink_metadata(path).ok()?.len().min(MAX_NEW);
    *left = left.checked_sub(size)?;
    match on_disk(path) {
        OnDisk::Text(l) => Some(u32::try_from(l.len()).unwrap_or(u32::MAX)),
        OnDisk::Link(_) => Some(1),
        OnDisk::Other(_) => None,
    }
}

/// Whether a file was written between then and now. (A time still to come
/// says nothing about when that was.)
fn written_since(file: &Path, begun: SystemTime) -> bool {
    std::fs::symlink_metadata(file)
        .and_then(|m| m.modified())
        .is_ok_and(|t| (begun..=SystemTime::now()).contains(&t))
}

/// See [`Change::stamp`].
pub(crate) fn stamp(top: &Path, c: &Change) -> u64 {
    let mut h = std::hash::DefaultHasher::new();
    (&c.old, c.status).hash(&mut h);
    if let Ok(m) = std::fs::symlink_metadata(top.join(&c.path)) {
        (size_and_times(&m), runs(&m)).hash(&mut h);
    }
    h.finish()
}

/// The same of a file's size and times alone.
fn on_disk_stamp(file: &Path) -> Option<u64> {
    let meta = std::fs::symlink_metadata(file).ok()?;
    let mut h = std::hash::DefaultHasher::new();
    size_and_times(&meta).hash(&mut h);
    Some(h.finish())
}

/// A copy can keep the time its original was written (`cp -p`). When the file
/// itself last changed in any way nobody can choose.
fn size_and_times(m: &std::fs::Metadata) -> impl std::hash::Hash {
    #[cfg(unix)]
    let changed = {
        use std::os::unix::fs::MetadataExt as _;
        (m.ctime(), m.ctime_nsec())
    };
    #[cfg(not(unix))]
    let changed = ();
    (m.len(), m.modified().ok(), changed)
}

/// Whether a file is a program: git keeps that too.
fn runs(m: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    return std::os::unix::fs::PermissionsExt::mode(&m.permissions()) & 0o100 != 0;
    #[cfg(not(unix))]
    {
        let _ = m;
        false
    }
}

/// Where the diff starts, and how far the branch and its base are apart.
fn start_of<C: Checkout + ?Sized>(
    at: &C,
    since: &Since,
    head: Option<&str>,
    cache: &mut Cache,
) -> Result<(String, u32, u32)> {
    let Some(head) = head else {
        // No commit yet: everything is new.
        let empty = look_text(at, &["hash-object", "-t", "tree", "--stdin"])?;
        return Ok((empty.trim().to_owned(), 0, 0));
    };
    let tip_of = |name: &str| -> Option<String> {
        // A name git would take for an option is no branch.
        if name.starts_with('-') {
            return None;
        }
        // A branch, also where a tag has its name; else any commit.
        let full = ["heads", "remotes"].map(|k| format!("refs/{k}/{name}"));
        let format = "--format=%(refname) %(objectname)";
        let known = look_text(at, &["for-each-ref", format, &full[0], &full[1]]).ok()?;
        let branch = full.iter().find_map(|f| {
            known
                .lines()
                .filter_map(|l| l.split_once(' '))
                .find(|(r, _)| r == f)
                .map(|(_, id)| id.to_owned())
        });
        branch.or_else(|| {
            let commit = format!("{name}^{{commit}}");
            look_text(at, &["rev-parse", "--verify", "--quiet", &commit])
                .ok()
                .map(|s| s.trim().to_owned())
        })
    };
    let (tip, fallback) = match since {
        Since::LastCommit => return Ok((head.to_owned(), 0, 0)),
        // Its files are in no commit: [`crate::turns`] compares them.
        Since::LastTurn => {
            return Err(WorktreeError::Invalid("a turn is no commit".into()));
        }
        Since::Branch(name) => (
            tip_of(name).ok_or_else(|| {
                WorktreeError::Invalid(format!("there is no branch or commit named {name}"))
            })?,
            None,
        ),
        Since::Base { branch, commit } => (
            tip_of(branch).unwrap_or_else(|| commit.clone()),
            Some(commit),
        ),
    };
    if let Some(s) = &cache.start
        && s.head == head
        && s.tip == tip
    {
        return Ok((s.commit.clone(), s.ahead, s.behind));
    }
    let commit = match (look_text(at, &["merge-base", &tip, head]), fallback, since) {
        (Ok(c), ..) => c.trim().to_owned(),
        (Err(_), Some(c), _) => c.clone(),
        (Err(_), None, Since::Branch(name)) => {
            return Err(WorktreeError::Invalid(format!(
                "this branch and {name} have no commit in common"
            )));
        }
        (Err(e), ..) => return Err(e),
    };
    let apart = format!("{tip}...{head}");
    let counts =
        look_text(at, &["rev-list", "--left-right", "--count", &apart]).unwrap_or_default();
    let mut n = counts
        .split_whitespace()
        .map(|x| x.parse::<u32>().unwrap_or(0));
    let behind = n.next().unwrap_or(0);
    let ahead = n.next().unwrap_or(0);
    cache.start = Some(Start {
        head: head.to_owned(),
        tip,
        commit: commit.clone(),
        ahead,
        behind,
    });
    Ok((commit, ahead, behind))
}

/// `git status` with everything in it a look needs.
const STATUS: [&str; 8] = [
    "status",
    "--porcelain=v2",
    "-z",
    "--branch",
    // Not against the branch it follows: that takes long, and is not used.
    "--no-ahead-behind",
    "--untracked-files=all",
    "--no-renames",
    NO_INNER,
];

/// Its options for a diff that runs nothing.
const QUIET: [&str; 4] = [
    "--no-ext-diff",
    "--no-textconv",
    "--submodule=short",
    NO_INNER,
];

/// What git's message means in a partial clone: the rest of it is on a
/// server, and looking fetches nothing.
fn explained<C: Checkout + ?Sized>(at: &C, e: WorktreeError) -> WorktreeError {
    match e {
        WorktreeError::Git { args, message }
            if look_text(at, &["config", "--get", "extensions.partialClone"]).is_ok() =>
        {
            WorktreeError::Git {
                args,
                message: format!(
                    "{message} (this is a partial clone: `git diff` in a shell fetches what is missing)"
                ),
            }
        }
        e => e,
    }
}

/// What changed in `at` since `since`: its commits and its edits.
pub fn look<C: Checkout + ?Sized>(at: &C, since: &Since, cache: &mut Cache) -> Result<Changes> {
    let file = cache.take_index(at)?;
    let (mut git, filters_aside) = at.look()?;
    git.args(LIMITS)
        .env("GIT_INDEX_FILE", &file)
        // The copy may be written: the next look is quicker for it.
        .env("GIT_OPTIONAL_LOCKS", "1");
    let (text, _) = run_look(git, &STATUS, None)?;
    let text = String::from_utf8_lossy(&text).into_owned();
    let status = parse_status(&text);
    let (start, ahead, behind) = start_of(at, since, status.head.as_deref(), cache)?;
    let top = at.path();
    let seen = Seen {
        status: text,
        start,
        ahead,
        behind,
    };
    if let Some((before, changes)) = &cache.last
        && *before == seen
        && changes.left_out == 0
        && changes
            .files
            .iter()
            .all(|f| f.stamp == stamp(top, f) && f.hidden == cache.hidden.contains(&f.path))
        && cache
            .unlisted
            .iter()
            .all(|(path, was)| on_disk_stamp(&top.join(path)) == *was)
    {
        let changes = changes.clone();
        if cache.index_moved() {
            cache.moved += 1;
        }
        return Ok(changes);
    }
    cache.moved += 1;
    let diff = |how: &[&str]| -> Result<Vec<Change>> {
        let (mut git, _) = at.look()?;
        git.args(LIMITS).env("GIT_INDEX_FILE", &file);
        let mut args = how.to_vec();
        args.extend(["--raw", "--no-abbrev", "-z"]);
        args.extend(QUIET);
        args.push(&seen.start);
        let (text, _) = run_look(git, &args, None)?;
        Ok(parse_diff_list(&String::from_utf8_lossy(&text)))
    };
    let begun = SystemTime::now();
    let (mut files, uncounted) = match diff(&["diff", "--numstat", "-M"]) {
        Ok(files) => (files, None),
        // One file that cannot be read, or an old one that is not here,
        // ends it: the list goes without looking into any, not even to see
        // whether it was only touched.
        Err(e) => {
            let list = ["-c", "diff.autoRefreshIndex=false", "diff", "--no-renames"];
            (
                diff(&list).map_err(|e| explained(at, e))?,
                Some(explained(at, e).to_string()),
            )
        }
    };
    let kept = lfs_kept(at, &status, &files, cache);
    files.retain(|f| !kept.contains(&(f.path.clone(), f.old.clone())));
    let mut tracked = status.tracked;
    for t in &mut tracked {
        t.edited &= !kept.contains(&(t.path.clone(), t.blob.clone()));
    }
    for path in &status.unmerged {
        match files.iter_mut().find(|f| f.path == *path) {
            Some(f) => f.status = 'U',
            None => files.push(Change {
                path: path.clone(),
                status: 'U',
                ..Change::default()
            }),
        }
    }
    let mut unlisted: BTreeSet<String> = tracked.iter().map(|t| t.path.clone()).collect();
    unlisted.extend(kept.into_iter().map(|(path, _)| path));
    for f in &files {
        unlisted.remove(&f.path);
    }
    let uncommitted = tracked.iter().any(|t| t.staged || t.edited)
        || !status.unmerged.is_empty()
        || !status.untracked.is_empty();
    let unstaged = tracked
        .into_iter()
        .filter(|t| t.edited && !cache.hidden.contains(&t.path))
        .map(|t| t.path)
        .chain(status.untracked.iter().cloned())
        .collect();
    let found = files.len() + status.untracked.len();
    files.truncate(MAX_FILES);
    let room = MAX_FILES - files.len();
    files.extend(status.untracked.into_iter().take(room).map(|path| Change {
        path,
        status: '?',
        removed: Some(0),
        ..Change::default()
    }));
    let mut lines = HashMap::new();
    let mut left = MAX_COUNTED;
    for f in &mut files {
        f.stamp = stamp(top, f);
        f.hidden = cache.hidden.contains(&f.path);
        if f.status == '?' {
            f.added = match cache.lines.get(&f.path) {
                Some((s, n)) if *s == f.stamp => *n,
                _ => lines_of(&top.join(&f.path), &mut left),
            };
            lines.insert(f.path.clone(), (f.stamp, f.added));
        }
    }
    cache.lines = lines;
    files.sort_by(|a, b| a.path.cmp(&b.path));
    let changes = Changes {
        left_out: found - files.len(),
        files,
        ahead,
        behind,
        uncommitted,
        unstaged,
        branch: status.branch,
        merge_base: seen.start.clone(),
        filters_aside,
        submodules: top.join(".gitmodules").is_file(),
        uncounted,
        turn: None,
        not_compared: Vec::new(),
    };
    // One written meanwhile may have been counted before that: the next
    // look counts again.
    let listed = changes.files.iter().map(|f| &f.path);
    let changing = listed
        .chain(&unlisted)
        .any(|path| written_since(&top.join(path), begun));
    cache.unlisted = unlisted
        .into_iter()
        .map(|path| {
            let stamp = on_disk_stamp(&top.join(&path));
            (path, stamp)
        })
        .collect();
    cache.last = (!changing).then(|| (seen, changes.clone()));
    // By the diff too.
    cache.index_moved();
    Ok(changes)
}

/// What is staged for the next commit, against the last one.
pub fn staged<C: Checkout + ?Sized>(at: &C) -> Result<Vec<Change>> {
    let mut args = vec!["diff", "--cached", "--raw", "--no-abbrev", "-z"];
    args.extend(["--numstat", "-M"]);
    args.extend(QUIET);
    let mut git = at.look()?.0;
    git.args(LIMITS);
    let (text, _) = run_look(git, &args, None)?;
    let mut files = parse_diff_list(&String::from_utf8_lossy(&text));
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(files)
}

/// Whether something is `staged` that `shown` did not list.
pub fn beyond(shown: &Changes, staged: &[Change]) -> bool {
    let known: BTreeSet<&str> = shown.files.iter().flat_map(paths).collect();
    // Those not listed were only counted, a renamed one once.
    let new = staged
        .iter()
        .filter(|f| paths(f).any(|p| !known.contains(p)));
    new.count() > shown.left_out
}

/// Where it is, and where it was. (A new repository has a `/` at the end
/// until it is staged.)
fn paths(f: &Change) -> impl Iterator<Item = &str> {
    std::iter::once(f.path.trim_end_matches('/')).chain(f.old_path.as_deref())
}

/// The files in `shown` that were to go into the commit and are not `staged`.
pub fn missing(shown: &Changes, staged: &[Change]) -> Vec<String> {
    let there: BTreeSet<&str> = staged.iter().flat_map(paths).collect();
    let listed = shown.files.iter().filter(|f| f.goes_in());
    listed
        .filter(|f| !there.contains(f.path.as_str()))
        .map(|f| f.path.clone())
        .collect()
}

/// The files in `shown` that go into a commit and are others now than when it
/// was made, or cannot be looked at (a name that is no text).
pub fn changed_since(top: &Path, shown: &Changes) -> BTreeSet<String> {
    let gone = |f: &Change| std::fs::symlink_metadata(top.join(&f.path)).is_err();
    shown
        .files
        .iter()
        .filter(|f| f.goes_in())
        .filter(|f| f.stamp != stamp(top, f) || (f.status != 'D' && gone(f)))
        .map(|f| f.path.clone())
        .collect()
}

/// The files a commit has, against what it follows (empty: nothing).
pub fn committed<C: Checkout + ?Sized>(at: &C, from: &str, to: &str) -> Result<Vec<String>> {
    let mut args = vec!["diff-tree", "-r", "--name-only", "--no-commit-id", "-z"];
    if from.is_empty() {
        args.extend(["--root", to]);
    } else {
        args.extend([from, to]);
    }
    Ok(look_text(at, &args)?
        .split('\0')
        .filter(|p| !p.is_empty())
        .map(str::to_owned)
        .collect())
}

/// The files Git LFS keeps that did not change, as (path, git's id): git
/// has a pointer in their place (their size and hash), and without the
/// filter that makes one it takes each file it looks into for changed.
fn lfs_kept<C: Checkout + ?Sized>(
    at: &C,
    status: &Status,
    files: &[Change],
    cache: &mut Cache,
) -> BTreeSet<(String, String)> {
    let mut asked: BTreeSet<(String, String)> = files
        .iter()
        // A pointer has three lines, four with an extension.
        .filter(|f| f.status == 'M' && f.removed.is_none_or(|n| n <= 9))
        .map(|f| (f.path.clone(), f.old.clone()))
        .collect();
    let edited = status.tracked.iter().filter(|t| t.edited);
    asked.extend(edited.map(|t| (t.path.clone(), t.blob.clone())));
    let paths: Vec<&str> = asked.iter().map(|(p, _)| p.as_str()).collect();
    let of_lfs: BTreeSet<String> = attributes(at, "filter", &paths)
        .into_iter()
        .filter(|(_, v)| v == "lfs")
        .map(|(p, _)| p)
        .collect();
    let mut hashes = std::mem::take(&mut cache.hashes);
    asked.retain(|(path, blob)| {
        let mut same = || {
            let size = ["cat-file", "-s", blob];
            if !of_lfs.contains(path)
                || look_text(at, &size).ok()?.trim().parse::<u64>().ok()? > 1024
            {
                return None;
            }
            let (oid, size) = parse_pointer(&look_text(at, &["cat-file", "blob", blob]).ok()?)?;
            let file = at.path().join(path);
            let meta = std::fs::symlink_metadata(&file).ok()?;
            if !meta.is_file() || meta.len() != size {
                return None;
            }
            let stamp = on_disk_stamp(&file)?;
            let hash = match hashes.remove(path) {
                Some((s, hash)) if s == stamp => hash,
                _ => sha256(&file)?,
            };
            let same = hash == oid;
            cache.hashes.insert(path.clone(), (stamp, hash));
            same.then_some(())
        };
        same().is_some()
    });
    asked
}

/// The hash and size in a Git LFS pointer.
fn parse_pointer(text: &str) -> Option<(String, u64)> {
    if !text.starts_with("version https://git-lfs") {
        return None;
    }
    let field = |name: &str| text.lines().find_map(|l| l.strip_prefix(name));
    Some((
        field("oid sha256:")?.trim().to_owned(),
        field("size ")?.trim().parse().ok()?,
    ))
}

fn sha256(file: &Path) -> Option<String> {
    use sha2::Digest as _;
    let mut h = sha2::Sha256::new();
    let mut f = std::fs::File::open(file).ok()?;
    let mut part = vec![0; 128 * 1024];
    loop {
        match f.read(&mut part).ok()? {
            0 => break,
            n => h.update(&part[..n]),
        }
    }
    Some(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// What `wt` changed against its base: its commits and its edits.
pub fn of(wt: &Worktree) -> Result<Changes> {
    look(wt, &wt.since(), &mut Cache::default())
}

/// What a file's change is made of, to know it by later: another change
/// gives another one. `None` when that cannot be said.
pub fn print(top: &Path, c: &Change) -> Option<String> {
    use sha2::Digest as _;
    let mut h = sha2::Sha256::new();
    h.update(c.old.as_bytes());
    let path = top.join(&c.path);
    match std::fs::symlink_metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => h.update(b"\0gone"),
        Err(_) => return None,
        Ok(m) if m.is_symlink() => {
            h.update(b"\0link");
            h.update(std::fs::read_link(&path).ok()?.to_string_lossy().as_bytes());
        }
        Ok(m) if !m.is_file() => return None,
        Ok(m) if m.len() > MAX_HASHED => {
            let at = m.modified().ok()?.duration_since(std::time::UNIX_EPOCH);
            h.update(format!("\0large {} {:?}", m.len(), at.ok()?));
        }
        Ok(m) => {
            h.update(if runs(&m) {
                &b"\0program"[..]
            } else {
                b"\0file"
            });
            let mut f = std::fs::File::open(&path).ok()?;
            std::io::copy(&mut f, &mut h).ok()?;
        }
    }
    Some(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// Which of `paths` the repository's `.gitattributes` call generated
/// (`linguist-generated`, as GitHub folds them).
pub fn generated<C: Checkout + ?Sized>(at: &C, paths: &[&str]) -> Vec<String> {
    if paths.is_empty() || !attributes_are_shown(at) {
        return Vec::new();
    }
    let mut said: Vec<String> = attributes(at, "linguist-generated", paths)
        .into_iter()
        .filter(|(_, v)| matches!(v.as_str(), "set" | "true"))
        .map(|(p, _)| p)
        .collect();
    // The files whose rules they are: a review does not show one that git
    // was told to ignore.
    let rules = |path: &str| -> Vec<String> {
        Path::new(path)
            .ancestors()
            .skip(1)
            .map(|d| d.join(".gitattributes"))
            .filter(|f| at.path().join(f).exists())
            .map(|f| f.to_string_lossy().replace('\\', "/"))
            .collect()
    };
    let all: BTreeSet<String> = said.iter().flat_map(|p| rules(p)).collect();
    let mut list = vec!["--literal-pathspecs", "ls-files", "-z", "--"];
    list.extend(all.iter().map(String::as_str));
    let tracked = if all.is_empty() {
        String::new()
    } else {
        look_text(at, &list).unwrap_or_default()
    };
    let tracked: BTreeSet<&str> = tracked.split('\0').collect();
    said.retain(|p| rules(p).iter().all(|r| tracked.contains(r.as_str())));
    said
}

/// What `.gitattributes` says about `name` for each of `paths`.
fn attributes<C: Checkout + ?Sized>(at: &C, name: &str, paths: &[&str]) -> Vec<(String, String)> {
    use std::io::Write as _;
    if paths.is_empty() {
        return Vec::new();
    }
    let ask = || {
        let mut child = at
            .look()
            .ok()?
            .0
            // Rules from elsewhere, which a repository's settings can name.
            .args(["-c", "core.attributesFile="])
            .args(["check-attr", "--stdin", "-z", name])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let mut stdin = child.stdin.take()?;
        let text: String = paths.iter().flat_map(|p| [*p, "\0"]).collect();
        // It answers while it reads: a full pipe on both sides would wait
        // forever.
        let writer = std::thread::spawn(move || stdin.write_all(text.as_bytes()));
        let out = child.wait_with_output().ok()?;
        let _ = writer.join();
        Some(String::from_utf8_lossy(&out.stdout).into_owned())
    };
    parse_attributes(&ask().unwrap_or_default())
}

/// Whether all rules about generated files are files a review shows when
/// they change. `.git/info/attributes` is not: a script could fold code away
/// with it.
fn attributes_are_shown<C: Checkout + ?Sized>(at: &C) -> bool {
    let own = at.git_dir().ok();
    let shared = Some(at.main().join(".git"));
    own.into_iter().chain(shared).all(|dir| {
        match std::fs::read_to_string(dir.join("info").join("attributes")) {
            Ok(rules) => !rules.contains("linguist-generated") && !rules.contains("[attr]"),
            Err(e) => e.kind() != std::io::ErrorKind::InvalidData,
        }
    })
}

/// `git check-attr -z`: path, attribute, value, each ended by a NUL.
fn parse_attributes(text: &str) -> Vec<(String, String)> {
    let parts: Vec<&str> = text.split('\0').collect();
    parts
        .chunks_exact(3)
        .map(|c| (c[0].to_owned(), c[2].to_owned()))
        .collect()
}

// ---------------------------------------------------------------- a diff

/// What a diff line is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineKind {
    /// `diff --git`, `index`, `---`, `+++`.
    Header,
    /// `@@ -a,b +c,d @@`.
    Hunk,
    Add,
    Del,
    Context,
    /// A note in place of a diff (binary, too large).
    Note,
}

/// A line of a file's diff, with its numbers in the old and new file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: LineKind,
    pub text: String,
    pub old: Option<u32>,
    pub new: Option<u32>,
}

impl DiffLine {
    pub(crate) fn plain(kind: LineKind, text: impl Into<String>) -> Self {
        Self {
            kind,
            text: text.into(),
            old: None,
            new: None,
        }
    }
}

/// Parses a unified diff into numbered lines.
pub fn parse_diff(text: &str) -> Vec<DiffLine> {
    let mut out = Vec::new();
    let (mut old, mut new) = (0u32, 0u32);
    let mut in_hunk = false;
    for line in text.split_terminator('\n') {
        if line.starts_with("@@") {
            // @@ -a[,b] +c[,d] @@
            let nums: Vec<u32> = line
                .split_whitespace()
                .skip(1)
                .take(2)
                .filter_map(|t| t.get(1..)?.split(',').next()?.parse().ok())
                .collect();
            if let [a, c] = nums[..] {
                old = a;
                new = c;
            }
            in_hunk = true;
            out.push(DiffLine::plain(LineKind::Hunk, line));
        } else if !in_hunk || line.starts_with("diff --git") {
            in_hunk = false;
            out.push(DiffLine::plain(LineKind::Header, line));
        } else if let Some(t) = line.strip_prefix('+') {
            out.push(DiffLine {
                kind: LineKind::Add,
                text: t.to_owned(),
                old: None,
                new: Some(new),
            });
            new = new.saturating_add(1);
        } else if let Some(t) = line.strip_prefix('-') {
            out.push(DiffLine {
                kind: LineKind::Del,
                text: t.to_owned(),
                old: Some(old),
                new: None,
            });
            old = old.saturating_add(1);
        } else if line.starts_with('\\') {
            out.push(DiffLine::plain(LineKind::Note, line));
        } else {
            let t = line.strip_prefix(' ').unwrap_or(line);
            out.push(DiffLine {
                kind: LineKind::Context,
                text: t.to_owned(),
                old: Some(old),
                new: Some(new),
            });
            old = old.saturating_add(1);
            new = new.saturating_add(1);
        }
    }
    // In a file whose lines all end in CR LF that says nothing; where only
    // some do, it is what changed.
    let content =
        |l: &DiffLine| matches!(l.kind, LineKind::Add | LineKind::Del | LineKind::Context);
    let all = out
        .iter()
        .filter(|l| content(l))
        .all(|l| l.text.ends_with('\r'));
    for l in &mut out {
        if (all || !content(l)) && l.text.ends_with('\r') {
            l.text.pop();
        }
    }
    out
}

/// A new file as a diff: all of it added.
fn new_file(path: &Path) -> Vec<DiffLine> {
    match on_disk(path) {
        OnDisk::Text(lines) => lines
            .into_iter()
            .zip(1u32..)
            .map(|(text, n)| DiffLine {
                kind: LineKind::Add,
                text,
                old: None,
                new: Some(n),
            })
            .collect(),
        OnDisk::Link(to) => vec![
            DiffLine::plain(LineKind::Note, "a link to:"),
            DiffLine {
                kind: LineKind::Add,
                text: to,
                old: None,
                new: Some(1),
            },
        ],
        OnDisk::Other(why) => vec![DiffLine::plain(LineKind::Note, why)],
    }
}

/// Whether a file on disk looks like text that can be shown.
fn is_text(path: &Path) -> bool {
    let start = || {
        let m = std::fs::symlink_metadata(path).ok()?;
        if !m.is_file() || m.len() >= TOO_LARGE {
            return None;
        }
        let mut bytes = Vec::new();
        let f = std::fs::File::open(path).ok()?;
        f.take(8000).read_to_end(&mut bytes).ok()?;
        Some(!bytes.contains(&0))
    };
    start() == Some(true)
}

/// A changed file's diff from `start` ([`Changes::merge_base`]), with the
/// copy of git's index a look worked on ([`Cache::index_file`]).
pub fn file_diff<C: Checkout + ?Sized>(
    at: &C,
    change: &Change,
    start: &str,
    index: Option<&Path>,
) -> Result<Vec<DiffLine>> {
    let path = at.path().join(&change.path);
    if change.status == '?' {
        return Ok(new_file(&path));
    }
    if change.path.contains(char::REPLACEMENT_CHARACTER) {
        return Ok(vec![DiffLine::plain(
            LineKind::Note,
            "its name is not UTF-8, so TermOS cannot ask git about it",
        )]);
    }
    let ask = |more: &[&str]| -> Result<(Vec<DiffLine>, bool)> {
        let (mut git, _) = at.look()?;
        // A name with `*` or `:` in it is that file.
        git.args(LIMITS).arg("--literal-pathspecs");
        match index {
            Some(f) => git.env("GIT_INDEX_FILE", f),
            // Else it writes git's own, when a file has another time and
            // the same content.
            None => git.args(["-c", "diff.autoRefreshIndex=false"]),
        };
        let mut args = vec!["diff", "--no-color", "-M"];
        // The files as they are: the line numbers are theirs.
        args.extend(QUIET);
        args.extend(more);
        args.extend([start, "--"]);
        args.extend(change.old_path.as_deref());
        args.push(&change.path);
        let (mut bytes, cut) =
            run_look(git, &args, Some(MAX_DIFF)).map_err(|e| explained(at, e))?;
        if cut {
            let end = bytes.iter().rposition(|b| *b == b'\n').unwrap_or(0);
            bytes.truncate(end);
        }
        Ok((parse_diff(&String::from_utf8_lossy(&bytes)), cut))
    };
    let compared = |lines: &[DiffLine]| lines.iter().any(|l| l.kind == LineKind::Hunk);
    let (mut lines, mut cut) = ask(&[])?;
    let opaque = !compared(&lines) && lines.iter().any(|l| l.text.starts_with("Binary files "));
    let mut notes = Vec::new();
    if opaque && is_text(&path) {
        // `-diff` in `.gitattributes`: often for lock files, but it hides
        // code as well.
        (lines, cut) = ask(&["--text"])?;
        notes.push("the repository calls it binary; it is text, and shown as that");
    } else if opaque {
        let large =
            std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file() && m.len() >= TOO_LARGE);
        notes.push(if large {
            "too large to compare line by line"
        } else {
            "a binary file"
        });
    }
    if lines
        .iter()
        .any(|l| l.kind == LineKind::Del && l.text.starts_with("version https://git-lfs."))
    {
        notes.push("it is kept with Git LFS: this compares it with git's pointer to it");
    }
    if change.hidden {
        notes.push(
            "git was told not to look at this file (assume-unchanged or skip-worktree): a commit leaves it out",
        );
    }
    let notes = notes
        .into_iter()
        .map(|n| DiffLine::plain(LineKind::Note, n));
    lines = notes.chain(lines).collect();
    if cut {
        lines.push(DiffLine::plain(
            LineKind::Note,
            format!(
                "the rest is not shown: this diff is longer than {} MiB",
                MAX_DIFF / (1024 * 1024)
            ),
        ));
    }
    Ok(lines)
}

/// The whole diff of `wt` against its base, as text: committed and not,
/// new files included (written here, so the index is left alone).
pub fn diff_text(wt: &Worktree) -> Result<String> {
    let mut cache = Cache::default();
    let file = cache.take_index(wt)?;
    let ask = |args: &[&str]| -> Result<String> {
        let (mut git, _) = wt.look()?;
        git.env("GIT_INDEX_FILE", &file)
            .env("GIT_OPTIONAL_LOCKS", "1");
        let (out, _) = run_look(git, args, None)?;
        Ok(String::from_utf8_lossy(&out).into_owned())
    };
    let status = parse_status(&ask(&STATUS)?);
    let (start, ..) = start_of(wt, &wt.since(), status.head.as_deref(), &mut cache)?;
    let mut args = vec!["diff", "--no-color", "-M"];
    args.extend(QUIET);
    args.push(&start);
    let mut text = ask(&args)?;
    for p in &status.untracked {
        text.push_str(&format!(
            "diff --git a/{p} b/{p}\nnew file\n--- /dev/null\n+++ b/{p}\n"
        ));
        let lines = match on_disk(&wt.path.join(p)) {
            OnDisk::Text(lines) => lines,
            OnDisk::Link(to) => vec![to],
            OnDisk::Other(why) => {
                text.push_str(&format!("({why})\n"));
                continue;
            }
        };
        text.push_str(&format!("@@ -0,0 +1,{} @@\n", lines.len()));
        for l in lines {
            text.push('+');
            text.push_str(&l);
            text.push('\n');
        }
    }
    Ok(text)
}

/// Every parser of git's output here, for the fuzzer.
#[doc(hidden)]
pub fn fuzz(text: &str) {
    let s = parse_status(text);
    let files = parse_diff_list(text);
    // Each file once.
    let names: BTreeMap<&str, ()> = files.iter().map(|f| (f.path.as_str(), ())).collect();
    assert_eq!(names.len(), files.len());
    let _ = (s, parse_diff(text), parse_attributes(text));
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::checkout::{Own, base_of, unfinished};

    /// A repository with a commit on `main`, and its checkout.
    pub(crate) fn repo() -> (tempfile::TempDir, Own) {
        let dir = tempfile::tempdir().expect("tempdir");
        let top = dir.path().join("api");
        std::fs::create_dir_all(top.join("src")).expect("mkdir");
        run(&top, &["init", "-q", "-b", "main"]);
        run(&top, &["config", "user.name", "Fixture"]);
        run(&top, &["config", "user.email", "fixture@example.com"]);
        run(&top, &["config", "commit.gpgsign", "false"]);
        write(&top, "a.txt", "one\ntwo\nthree\n");
        write(&top, "src/old.rs", "1\n2\n3\n4\n5\n6\n");
        run(&top, &["add", "-A"]);
        run(&top, &["commit", "-q", "-m", "first"]);
        let own = Own::find(&top.join("src")).expect("a checkout");
        (dir, own)
    }

    /// Git as the user or an agent runs it.
    pub(crate) fn run(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    pub(crate) fn write(dir: &Path, name: &str, text: &str) {
        std::fs::write(dir.join(name), text).expect("write");
    }

    fn now(own: &Own, since: &Since) -> Changes {
        look(own, since, &mut Cache::default()).expect("a look")
    }

    fn row(c: &Changes, path: &str) -> (char, Option<u32>, Option<u32>) {
        let f = c.files.iter().find(|f| f.path == path);
        let f = f.unwrap_or_else(|| panic!("{path} is not in {:?}", c.files));
        (f.status, f.added, f.removed)
    }

    #[test]
    fn diffs_parse_with_line_numbers() {
        let d = "diff --git a/a.txt b/a.txt\nindex 1..2 100644\n--- a/a.txt\n+++ b/a.txt\n@@ -1,3 +1,3 @@\n one\n-two\n+TWO\n three\n\\ No newline at end of file\n";
        let l = parse_diff(d);
        let kinds: Vec<LineKind> = l.iter().map(|x| x.kind).collect();
        use LineKind::*;
        assert_eq!(
            kinds,
            [
                Header, Header, Header, Header, Hunk, Context, Del, Add, Context, Note
            ]
        );
        assert_eq!((l[5].old, l[5].new), (Some(1), Some(1)));
        assert_eq!((l[6].old, l[6].new), (Some(2), None));
        assert_eq!((l[7].old, l[7].new), (None, Some(2)));
        assert_eq!((l[8].old, l[8].new), (Some(3), Some(3)));
        // A header cut in the middle of a letter.
        parse_diff("@@ é1 ü2 @@");
    }

    #[test]
    fn gits_lists_parse() {
        let zero = "0".repeat(40);
        let id = "a".repeat(40);
        let files = parse_diff_list(&format!(
            ":100644 100644 {id} {zero} M\0a.txt\0:100644 100644 {id} {id} R090\0old.rs\0new.rs\0:000000 100644 {zero} {id} A\0img.png\0:000000 100644 {zero} {zero} U\0c\0:100644 100644 {id} {zero} M\0c\x001\t1\ta.txt\x003\t0\t\0old.rs\0new.rs\0-\t-\timg.png\x004\t0\tc\0"
        ));
        assert_eq!(files.len(), 4);
        assert_eq!((files[0].added, files[0].removed), (Some(1), Some(1)));
        assert_eq!((&files[0].old, &files[2].old), (&id, &String::new()));
        assert_eq!(files[1].old_path.as_deref(), Some("old.rs"));
        assert_eq!((files[1].status, files[1].added), ('R', Some(3)));
        assert_eq!(files[2].added, None, "binary");
        assert_eq!((files[3].status, &files[3].old), ('U', &id));
        assert_eq!(files[3].added, Some(4));
        let s = parse_status(
            "# branch.oid abc\0# branch.head fix/x\0# branch.ab +1 -0\x001 .M N... 1 1 1 a b with space.txt\x002 R. N... 1 1 1 a b R100 new\0? old\0u UU N... 1 1 1 1 a b c in conflict\0? new file\0! ignored\0",
        );
        assert_eq!(s.head.as_deref(), Some("abc"));
        assert_eq!(s.branch.as_deref(), Some("fix/x"));
        let got: Vec<_> = s
            .tracked
            .iter()
            .map(|t| (t.path.as_str(), t.staged, t.edited))
            .collect();
        assert_eq!(got.len(), 2, "{got:?}");
        assert_eq!(s.unmerged, ["in conflict"]);
        assert_eq!(s.untracked, ["new file"]);
        let none = parse_status("# branch.oid (initial)\0# branch.head (detached)\0");
        assert_eq!((none.head, none.branch), (None, None));
    }

    #[test]
    fn a_checkout_is_compared_with_its_last_commit() {
        let (_dir, own) = repo();
        let top = own.path().to_owned();
        assert_eq!(own.label(), "api");
        assert!(now(&own, &Since::LastCommit).files.is_empty());
        write(&top, "a.txt", "one\nTWO\nthree\nfour\n");
        run(&top, &["mv", "src/old.rs", "src/new.rs"]);
        write(&top, "a new file.md", "x\ny\n");
        let c = now(&own, &Since::LastCommit);
        assert_eq!(row(&c, "a.txt"), ('M', Some(2), Some(1)));
        assert_eq!(row(&c, "src/new.rs"), ('R', Some(0), Some(0)));
        assert_eq!(row(&c, "a new file.md"), ('?', Some(2), Some(0)));
        assert_eq!((c.ahead, c.behind, c.uncommitted), (0, 0, true));
        assert_eq!(c.branch.as_deref(), Some("main"));
        let diff = |name: &str| {
            let f = c.files.iter().find(|f| f.path == name).expect("listed");
            file_diff(&own, f, &c.merge_base, None).expect("a diff")
        };
        assert!(
            diff("a.txt")
                .iter()
                .any(|l| l.kind == LineKind::Add && l.text == "TWO" && l.new == Some(2))
        );
        assert_eq!(diff("a new file.md").len(), 2);
        assert!(diff("src/new.rs").iter().any(|l| l.text.contains("old.rs")));
        // Committed: nothing left.
        run(&top, &["add", "-A"]);
        run(&top, &["commit", "-q", "-m", "second"]);
        assert_eq!(now(&own, &Since::LastCommit).files, []);
    }

    #[test]
    fn a_checkout_is_compared_with_a_branch() {
        let (_dir, own) = repo();
        let top = own.path().to_owned();
        assert_eq!(base_of(&own, Some("main")), None, "nothing else is there");
        run(&top, &["switch", "-q", "-c", "fix"]);
        write(&top, "a.txt", "one\n");
        run(&top, &["commit", "-qam", "shorter"]);
        write(&top, "b.txt", "new\n");
        // The base goes on.
        run(&top, &["switch", "-q", "main"]);
        write(&top, "other.txt", "x\n");
        run(&top, &["add", "other.txt"]);
        run(&top, &["commit", "-q", "-m", "elsewhere"]);
        run(&top, &["switch", "-q", "fix"]);
        assert_eq!(base_of(&own, Some("fix")).as_deref(), Some("main"));
        let since = Since::Branch("main".into());
        let mut cache = Cache::default();
        let c = look(&own, &since, &mut cache).expect("a look");
        assert_eq!(c.files.len(), 2, "not what the base got since: {c:?}");
        assert_eq!((c.ahead, c.behind, c.uncommitted), (1, 1, true));
        // Remembered, until the branch moves.
        assert_eq!(look(&own, &since, &mut cache).expect("a look"), c);
        run(&top, &["add", "-A"]);
        run(&top, &["commit", "-q", "-m", "two"]);
        let c = look(&own, &since, &mut cache).expect("a look");
        assert_eq!((c.ahead, c.uncommitted), (2, false));
        for bad in ["nowhere", "--all", "a b"] {
            let e = look(&own, &Since::Branch(bad.into()), &mut cache).expect_err(bad);
            assert!(e.to_string().contains("no branch"), "{e}");
        }
        // No commit in common.
        run(&top, &["switch", "-q", "--orphan", "alone"]);
        run(&top, &["commit", "-q", "--allow-empty", "-m", "alone"]);
        let e = look(&own, &since, &mut cache).expect_err("unrelated");
        assert!(e.to_string().contains("in common"), "{e}");
    }

    #[test]
    fn before_the_first_commit_all_is_new() {
        let dir = tempfile::tempdir().expect("tempdir");
        run(dir.path(), &["init", "-q", "-b", "main"]);
        write(dir.path(), "staged", "1\n");
        run(dir.path(), &["add", "staged"]);
        write(dir.path(), "not", "1\n2\n");
        let own = Own::find(dir.path()).expect("a checkout");
        for since in [Since::LastCommit, Since::Branch("main".into())] {
            let c = now(&own, &since);
            assert_eq!(row(&c, "staged"), ('A', Some(1), Some(0)));
            assert_eq!(row(&c, "not"), ('?', Some(2), Some(0)));
            assert!(c.uncommitted);
        }
        assert_eq!(base_of(&own, Some("main")), None);
        // Not a checkout at all.
        let e = Own::find(&dir.path().join(".git")).expect_err("the git folder");
        assert!(e.to_string().contains("not in a git checkout"), "{e}");
    }

    #[test]
    fn a_conflict_shows_as_one() {
        let (_dir, own) = repo();
        let top = own.path().to_owned();
        run(&top, &["switch", "-q", "-c", "x"]);
        write(&top, "a.txt", "theirs\n");
        run(&top, &["commit", "-qam", "x"]);
        run(&top, &["switch", "-q", "main"]);
        write(&top, "a.txt", "ours\n");
        run(&top, &["commit", "-qam", "y"]);
        assert_eq!(unfinished(&own), None);
        let merged = std::process::Command::new("git")
            .arg("-C")
            .arg(&top)
            .args(["merge", "x"])
            .output()
            .expect("git");
        assert!(!merged.status.success());
        assert_eq!(unfinished(&own), Some("a merge"));
        let c = now(&own, &Since::LastCommit);
        assert_eq!(row(&c, "a.txt").0, 'U');
        let lines = file_diff(&own, &c.files[0], &c.merge_base, None).expect("a diff");
        assert!(lines.iter().any(|l| l.text.starts_with("<<<<<<<")));
    }

    /// An agent's `git add` fails while something else holds the lock, and
    /// a changed index would be a change nobody made.
    #[test]
    fn a_look_leaves_gits_index_alone() {
        let (_dir, own) = repo();
        let top = own.path().to_owned();
        let index = top.join(".git/index");
        // Another time and the same content, which both `git status` and
        // `git diff` like to write down.
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(9);
        for name in ["a.txt", "src/old.rs"] {
            let f = std::fs::File::options().write(true).open(top.join(name));
            f.expect("open").set_modified(later).expect("a time");
        }
        write(&top, "new", "x\n");
        let before = std::fs::read(&index).expect("the index");
        std::fs::write(top.join(".git/index.lock"), "").expect("someone else's lock");
        let mut cache = Cache::default();
        for since in [Since::LastCommit, Since::Branch("main".into())] {
            let c = look(&own, &since, &mut cache).expect("a look");
            assert_eq!(c.files.len(), 1, "{c:?}");
            file_diff(&own, &c.files[0], &c.merge_base, None).expect("a diff");
        }
        std::fs::remove_file(top.join(".git/index.lock")).expect("the lock");
        // From the start: nothing is remembered.
        look(&own, &Since::LastCommit, &mut Cache::default()).expect("a look");
        let old = Change {
            path: "a.txt".into(),
            status: 'M',
            ..Change::default()
        };
        file_diff(&own, &old, "HEAD", None).expect("a diff");
        assert_eq!(std::fs::read(&index).expect("the index"), before);
        let names = std::fs::read_dir(top.join(".git")).expect("listed");
        assert!(!names.flatten().any(|e| e.file_name() == "index.lock"));
    }

    /// Nothing moved: the last look is the answer. What moves is seen, also
    /// when the list stays the same.
    #[test]
    fn a_look_remembers_the_last_one() {
        let (_dir, own) = repo();
        let top = own.path().to_owned();
        write(&top, "a.txt", "one\n");
        let mut cache = Cache::default();
        let mut again = || look(&own, &Since::LastCommit, &mut cache).expect("a look");
        let first = again();
        assert_eq!(again(), first);
        write(&top, "a.txt", "one\nmore\nand more\n");
        let second = again();
        assert_eq!(row(&second, "a.txt"), ('M', Some(2), Some(2)));
        // Told not to look at it, git leaves it out of a commit.
        run(&top, &["update-index", "--assume-unchanged", "a.txt"]);
        assert!(again().files[0].hidden);
        run(&top, &["update-index", "--no-assume-unchanged", "a.txt"]);
        write(&top, "new", "1\n");
        assert_eq!(again().files.len(), 2);
        // Staged by someone, and changed right after, within the same tick
        // of the clock.
        run(&top, &["add", "-A"]);
        write(&top, "src/old.rs", "changed\n");
        assert_eq!(again().files.len(), 3);
        run(&top, &["commit", "-qam", "all"]);
        assert_eq!(again().files, []);
    }

    /// A file that is again what it was where the comparison starts is not in
    /// the list, but in git's status: also after the next edit.
    #[test]
    fn a_file_that_is_back_at_its_start_can_change_again() {
        let (_dir, own) = repo();
        let top = own.path().to_owned();
        let first = std::fs::read_to_string(top.join("a.txt")).expect("read");
        run(&top, &["checkout", "-q", "-b", "work"]);
        write(&top, "a.txt", "two\n");
        run(&top, &["commit", "-qam", "two"]);
        let mut cache = Cache::default();
        let mut names = |since: &Since| -> Vec<String> {
            let c = look(&own, since, &mut cache).expect("a look");
            c.files.into_iter().map(|f| f.path).collect()
        };
        let edit = |text: &str| {
            write(&top, "a.txt", text);
            // Not just now: that is looked at again in any case.
            let early = SystemTime::now() - std::time::Duration::from_secs(60);
            let f = std::fs::File::options().write(true).open(top.join("a.txt"));
            f.expect("open").set_modified(early).expect("a time");
        };
        let main = Since::Branch("main".into());
        edit(&first);
        assert!(names(&main).is_empty() && names(&main).is_empty());
        edit("three\n");
        assert_eq!(names(&main), ["a.txt"]);
        run(&top, &["add", "-A"]);
        edit("two\n");
        let last = Since::LastCommit;
        assert!(names(&last).is_empty() && names(&last).is_empty());
        edit("four\n");
        assert_eq!(names(&last), ["a.txt"]);
    }

    /// Git can be told not to look at a file: an agent, or whoever made the
    /// folder, could hide a change that way.
    #[test]
    fn changes_git_does_not_mention_are_listed() {
        let (_dir, own) = repo();
        let top = own.path().to_owned();
        write(&top, "c.txt", "c\n");
        run(&top, &["add", "-A"]);
        run(&top, &["commit", "-qm", "more"]);
        run(&top, &["update-index", "--assume-unchanged", "a.txt"]);
        run(
            &top,
            &["update-index", "--skip-worktree", "src/old.rs", "c.txt"],
        );
        write(&top, "a.txt", "hidden\n");
        write(&top, "src/old.rs", "hidden\n");
        // As in a sparse checkout: not there, and not missed.
        std::fs::remove_file(top.join("c.txt")).expect("remove");
        assert_eq!(run(&top, &["status", "--porcelain"]), "");
        let mut cache = Cache::default();
        let c = look(&own, &Since::LastCommit, &mut cache).expect("a look");
        let names: Vec<&str> = c.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(names, ["a.txt", "src/old.rs"]);
        assert!(c.files.iter().all(|f| f.hidden));
        let index = cache.index_file();
        for f in &c.files {
            let lines = file_diff(&own, f, &c.merge_base, index.as_deref()).expect("a diff");
            assert!(lines[0].text.contains("a commit leaves it out"));
            assert!(lines.iter().any(|l| l.text == "hidden"), "{lines:?}");
        }
        // The checkout's own index still has it so.
        assert_eq!(run(&top, &["status", "--porcelain"]), "");
    }

    /// Neither can an object put in the place of another, nor a file called
    /// binary.
    #[test]
    fn what_changed_is_shown_whatever_the_repository_says() {
        let (_dir, own) = repo();
        let top = own.path().to_owned();
        write(&top, "a.txt", "one\ntwo\nthree\nfour\n");
        let was = run(&top, &["rev-parse", "HEAD:a.txt"]);
        let is = run(&top, &["hash-object", "-w", "a.txt"]);
        run(&top, &["replace", was.trim(), is.trim()]);
        write(&top, ".gitattributes", "src/* -diff\n");
        write(&top, "src/old.rs", "1\nnew\n");
        let c = now(&own, &Since::LastCommit);
        assert_eq!(row(&c, "a.txt"), ('M', Some(1), Some(0)));
        let f = c
            .files
            .iter()
            .find(|f| f.path == "src/old.rs")
            .expect("listed");
        let lines = file_diff(&own, f, &c.merge_base, None).expect("a diff");
        assert!(lines[0].text.contains("calls it binary"), "{lines:?}");
        assert!(lines.iter().any(|l| l.text == "new" && l.new == Some(2)));
        write(&top, "src/old.rs", "\0\0\n");
        let lines = file_diff(&own, f, &c.merge_base, None).expect("a diff");
        assert_eq!(lines[0].text, "a binary file");
    }

    /// One file git cannot read is no reason to show none.
    #[cfg(unix)]
    #[test]
    fn a_file_git_cannot_read_does_not_hide_the_others() {
        let (_dir, own) = repo();
        let top = own.path().to_owned();
        write(&top, "a.txt", "one\n");
        std::fs::remove_file(top.join("src/old.rs")).expect("remove");
        let made = std::process::Command::new("mkfifo")
            .arg(top.join("src/old.rs"))
            .status();
        assert!(made.expect("mkfifo").success());
        let c = now(&own, &Since::LastCommit);
        assert_eq!(row(&c, "a.txt").0, 'M');
        assert!(c.files.iter().any(|f| f.path == "src/old.rs"));
    }

    /// Files counted as many as a large look has.
    #[test]
    fn long_lists_are_read_quickly() {
        let id = "a".repeat(40);
        let n = 50_000;
        let mut text = String::new();
        for i in 0..n {
            text.push_str(&format!(":100644 100644 {id} {id} M\0src/f{i}\0"));
        }
        for i in 0..n {
            text.push_str(&format!("1\t2\tsrc/f{i}\0"));
        }
        let start = std::time::Instant::now();
        let files = parse_diff_list(&text);
        assert_eq!(files.len(), n);
        assert_eq!(files[n - 1].removed, Some(2));
        assert!(start.elapsed().as_secs() < 5, "{:?}", start.elapsed());
    }

    /// It stands where git expects a file, and never ends.
    #[cfg(unix)]
    #[test]
    fn a_link_to_a_pipe_is_not_waited_for() {
        let (dir, own) = repo();
        let pipe = dir.path().join("pipe");
        let made = std::process::Command::new("mkfifo").arg(&pipe).status();
        assert!(made.expect("mkfifo").success());
        std::os::unix::fs::symlink(&pipe, own.path().join("link")).expect("link");
        let c = now(&own, &Since::LastCommit);
        assert_eq!(row(&c, "link"), ('?', Some(1), Some(0)));
        assert!(print(own.path(), &c.files[0]).is_some());
    }

    #[test]
    fn a_branch_is_found_where_a_tag_has_its_name() {
        let (_dir, own) = repo();
        let top = own.path().to_owned();
        run(&top, &["switch", "-q", "-c", "fix"]);
        write(&top, "a.txt", "one\n");
        run(&top, &["commit", "-qam", "shorter"]);
        run(&top, &["tag", "main"]);
        let c = now(&own, &Since::Branch("main".into()));
        assert_eq!((c.files.len(), c.ahead), (1, 1));
        // A commit by its id, or by a tag alone.
        let id = run(&top, &["rev-parse", "heads/main"]);
        assert_eq!(now(&own, &Since::Branch(id.trim().into())).ahead, 1);
    }

    #[cfg(unix)]
    #[test]
    fn links_are_shown_not_followed() {
        let (_dir, own) = repo();
        let top = own.path().to_owned();
        // It never ends.
        std::os::unix::fs::symlink("/dev/zero", top.join("zero")).expect("link");
        std::os::unix::fs::symlink("nowhere", top.join("broken")).expect("link");
        let c = now(&own, &Since::LastCommit);
        assert_eq!(row(&c, "zero"), ('?', Some(1), Some(0)));
        let f = c.files.iter().find(|f| f.path == "zero").expect("listed");
        let lines = file_diff(&own, f, &c.merge_base, None).expect("a diff");
        assert_eq!(lines[1].text, "/dev/zero");
        assert!(print(&top, f).is_some());
    }

    #[test]
    fn a_print_is_the_changes_own() {
        let (_dir, own) = repo();
        let top = own.path().to_owned();
        write(&top, "a.txt", "one\n");
        write(&top, "new", "1\n");
        let at = |path: &str| {
            let c = now(&own, &Since::LastCommit);
            let f = c
                .files
                .into_iter()
                .find(|f| f.path == path)
                .expect("listed");
            (f.stamp, print(&top, &f))
        };
        let first = at("a.txt");
        assert!(first.1.is_some());
        assert_eq!(at("a.txt"), first);
        assert_ne!(at("new").1, first.1);
        write(&top, "a.txt", "one\ntwo\n");
        let second = at("a.txt");
        assert_ne!(second.1, first.1);
        assert_ne!(second.0, first.0);
        // Back as it was, only later: the same change.
        write(&top, "a.txt", "one\n");
        assert_eq!(at("a.txt").1, first.1);
        // Staging is no change to it.
        run(&top, &["add", "a.txt"]);
        assert_eq!(at("a.txt").1, first.1);
        std::fs::remove_file(top.join("a.txt")).expect("remove");
        assert_ne!(at("a.txt").1, first.1);
    }

    #[test]
    fn what_is_left_out_is_said() {
        let (_dir, own) = repo();
        let top = own.path().to_owned();
        for i in 0..MAX_FILES + 5 {
            write(&top, &format!("n{i}"), "");
        }
        write(&top, "a.txt", "changed\n");
        let c = now(&own, &Since::LastCommit);
        assert_eq!((c.files.len(), c.left_out), (MAX_FILES, 6));
        assert_eq!(row(&c, "a.txt").0, 'M', "tracked files come first");
        // A diff without an end.
        write(&top, "a.txt", &"a long line of text\n".repeat(200_000));
        let c = now(&own, &Since::LastCommit);
        let f = c.files.iter().find(|f| f.path == "a.txt").expect("listed");
        let lines = file_diff(&own, f, &c.merge_base, None).expect("a diff");
        let last = lines.last().expect("lines");
        assert!(last.text.starts_with("the rest is not shown"), "{last:?}");
    }

    #[test]
    fn names_are_names_not_patterns() {
        let (_dir, own) = repo();
        let top = own.path().to_owned();
        let odd = if cfg!(windows) { "[ab].txt" } else { "*.txt" };
        write(&top, odd, "1\n");
        run(&top, &["add", "-A"]);
        run(&top, &["commit", "-q", "-m", "odd"]);
        write(&top, odd, "2\n");
        write(&top, "a.txt", "changed too\n");
        let c = now(&own, &Since::LastCommit);
        let f = c.files.iter().find(|f| f.path == odd).expect("listed");
        let lines = file_diff(&own, f, &c.merge_base, None).expect("a diff");
        assert!(!lines.iter().any(|l| l.text == "changed too"), "{lines:?}");
        assert!(lines.iter().any(|l| l.text == "2"));
    }

    #[test]
    fn the_repository_says_what_is_generated() {
        let (_dir, own) = repo();
        write(
            own.path(),
            ".gitattributes",
            "*.gen linguist-generated\nsrc/*.rs linguist-generated=true\n*.no -linguist-generated\n",
        );
        assert!(generated(&own, &["x.gen"]).is_empty(), "not git's yet");
        run(own.path(), &["add", ".gitattributes"]);
        let got = generated(
            &own,
            &["x.gen", "src/old.rs", "a.txt", "y.no", "odd name.gen"],
        );
        assert_eq!(got, ["x.gen", "src/old.rs", "odd name.gen"]);
        assert!(generated(&own, &[]).is_empty());
        // Rules that no review shows do not count, nor do the others then.
        write(
            own.path(),
            ".git/info/attributes",
            "a.txt linguist-generated\n",
        );
        assert!(generated(&own, &["a.txt", "x.gen"]).is_empty());
        std::fs::remove_file(own.path().join(".git/info/attributes")).expect("remove");
        assert_eq!(generated(&own, &["x.gen"]), ["x.gen"]);
        // Nor those that git was told to ignore, or that are elsewhere.
        write(
            own.path(),
            "src/.gitattributes",
            "*.rs linguist-generated\n",
        );
        write(own.path(), ".git/info/exclude", "src/.gitattributes\n");
        write(own.path(), ".git/rules", "* linguist-generated\n");
        run(own.path(), &["config", "core.attributesFile", ".git/rules"]);
        assert_eq!(
            generated(&own, &["src/old.rs", "a.txt", "x.gen"]),
            ["x.gen"]
        );
    }

    /// An old version that is not here (a partial clone, a damaged
    /// repository) costs the numbers, not the list.
    #[test]
    fn a_missing_old_version_does_not_empty_the_list() {
        let (_dir, own) = repo();
        let top = own.path().to_owned();
        let old = run(&top, &["rev-parse", "HEAD:a.txt"]);
        run(&top, &["switch", "-q", "-c", "side"]);
        write(&top, "a.txt", "on the branch\n");
        run(&top, &["commit", "-qam", "two"]);
        write(&top, "a.txt", "and now\n");
        write(&top, "b.txt", "new\n");
        let (dir, file) = old.trim().split_at(2);
        let object = top.join(".git/objects").join(dir).join(file);
        std::fs::remove_file(object).expect("a loose object");
        let c = now(&own, &Since::Branch("main".into()));
        let names: Vec<&str> = c.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(names, ["a.txt", "b.txt"]);
        assert!(c.uncounted.is_some());
    }

    /// A file written while git compared is counted again.
    #[test]
    fn what_is_written_meanwhile_is_told_by_its_time() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(dir.path(), "a", "x");
        let file = dir.path().join("a");
        let now = SystemTime::now();
        let hour = std::time::Duration::from_secs(3600);
        for (time, during) in [(now - hour, false), (now, true), (now + hour, false)] {
            let f = std::fs::File::options().write(true).open(&file);
            f.expect("open").set_modified(time).expect("a time");
            assert_eq!(written_since(&file, now - hour / 60), during);
        }
    }

    /// Other line ends are a change like any other.
    #[test]
    fn changed_line_ends_are_shown() {
        let (_dir, own) = repo();
        run(own.path(), &["config", "core.autocrlf", "false"]);
        let lines = |text: &str| -> Vec<String> {
            write(own.path(), "a.txt", text);
            let c = now(&own, &Since::LastCommit);
            let lines = file_diff(&own, &c.files[0], &c.merge_base, None).expect("a diff");
            let shown = |l: &&DiffLine| matches!(l.kind, LineKind::Add | LineKind::Del);
            lines.iter().filter(shown).map(|l| l.text.clone()).collect()
        };
        assert_eq!(lines("one\ntwo\r\nthree\n"), ["two", "two\r"], "one line's");
        run(own.path(), &["commit", "-qam", "crlf"]);
        // From then on it is the file's way.
        write(own.path(), "a.txt", "one\r\ntwo\r\nthree\r\n");
        run(own.path(), &["commit", "-qam", "all of it"]);
        assert_eq!(lines("one\r\ntwo\r\nthree\r\nfour\r\n"), ["four"]);
    }

    /// What was marked read is compared by what it was the change of, too.
    #[test]
    fn a_print_says_what_the_change_is_from() {
        let (_dir, own) = repo();
        write(own.path(), "a.txt", "one\nTWO\n");
        let c = now(&own, &Since::LastCommit);
        let mut other = c.files[0].clone();
        other.old = "0123456789012345678901234567890123456789".into();
        assert_ne!(print(own.path(), &c.files[0]), print(own.path(), &other));
    }

    /// Git LFS: git has a pointer, the disk the file. It is changed when its
    /// content is.
    #[test]
    fn files_kept_with_lfs_are_compared_by_their_pointer() {
        use sha2::Digest as _;
        let (_dir, own) = repo();
        let top = own.path().to_owned();
        let content = "not \0 a pointer\n".repeat(200);
        let pointer = format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize {}\n",
            sha2::Sha256::digest(&content)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>(),
            content.len()
        );
        write(&top, "m.bin", &pointer);
        write(&top, "x.txt", &pointer);
        run(&top, &["add", "."]);
        write(&top, ".gitattributes", "*.bin filter=lfs -text\n");
        run(&top, &["add", ".gitattributes"]);
        run(&top, &["commit", "-q", "-m", "with lfs"]);
        for f in ["m.bin", "x.txt"] {
            write(&top, f, &content);
        }
        let mut cache = Cache::default();
        let mut paths = |since: &Since| {
            let c = look(&own, since, &mut cache).expect("a look");
            let paths: Vec<String> = c.files.iter().map(|f| f.path.clone()).collect();
            (paths, c.unstaged.into_iter().collect::<Vec<_>>())
        };
        let last = Since::LastCommit;
        // Only LFS's own files have a pointer.
        assert_eq!(paths(&last), (vec!["x.txt".into()], vec!["x.txt".into()]));
        run(&top, &["checkout", "-q", "x.txt"]);
        assert_eq!(paths(&last), (vec![], vec![]));
        let c = now(&own, &last);
        assert!(!c.uncommitted);
        // The same length, another content.
        write(&top, "m.bin", &content.replace("not", "NOT"));
        assert_eq!(paths(&last), (vec!["m.bin".into()], vec!["m.bin".into()]));
    }

    #[test]
    fn what_is_staged_is_told_from_the_rest() {
        let (_dir, own) = repo();
        let top = own.path().to_owned();
        write(&top, "a.txt", "one\nstaged\n");
        write(&top, "taken-back", "x\n");
        run(&top, &["add", "."]);
        std::fs::remove_file(top.join("taken-back")).expect("remove");
        let c = now(&own, &Since::LastCommit);
        assert_eq!(c.files.len(), 1, "{:?}", c.files);
        assert_eq!(c.unstaged.iter().collect::<Vec<_>>(), ["taken-back"]);
        let s = staged(&own).expect("listed");
        let names: Vec<(char, &str)> = s.iter().map(|f| (f.status, f.path.as_str())).collect();
        assert_eq!(names, [('M', "a.txt"), ('A', "taken-back")]);
        // What the user was shown covers what is staged, or not.
        assert!(beyond(&c, &s), "a file that was not listed");
        assert!(!beyond(&c, &s[..1]));
        assert!(changed_since(&top, &c).is_empty());
        write(&top, "a.txt", "one\nsomething else\n");
        assert_eq!(changed_since(&top, &c), BTreeSet::from(["a.txt".into()]));
        // One that is not listed is counted, a renamed one once.
        let moved = Change {
            path: "to".into(),
            old_path: Some("from".into()),
            status: 'R',
            ..Change::default()
        };
        let long = Changes {
            left_out: 1,
            ..c.clone()
        };
        assert!(!beyond(&long, std::slice::from_ref(&moved)));
        assert!(beyond(&long, &[moved.clone(), s[1].clone()]));
        assert!(beyond(&c, &[moved]));
        assert_eq!(missing(&c, &s[1..]), ["a.txt"]);
        assert!(missing(&c, &s).is_empty());
        // What stays out may change.
        let tool = Changes {
            files: vec![Change {
                path: "tool/".into(),
                status: '?',
                ..Change::default()
            }],
            ..Changes::default()
        };
        assert!(changed_since(&top, &tool).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_file_made_a_program_is_another_change() {
        use std::os::unix::fs::PermissionsExt as _;
        let (_dir, own) = repo();
        let top = own.path().to_owned();
        write(&top, "a.txt", "one\n");
        let at = || {
            let c = now(&own, &Since::LastCommit);
            (c.files[0].stamp, print(&top, &c.files[0]))
        };
        let before = at();
        let mode = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(top.join("a.txt"), mode).expect("chmod");
        let after = at();
        assert_ne!(before.0, after.0);
        assert_ne!(before.1, after.1);
    }

    /// In a repository inside: that one, not the one around it.
    #[test]
    fn a_checkout_is_found_from_any_folder_of_it() {
        let (dir, own) = repo();
        let top = own.path().to_owned();
        run(&top, &["worktree", "add", "-q", "../side", "-b", "side"]);
        let side = Own::find(&dir.path().join("side/src")).expect("a worktree of the user's");
        assert_eq!(side.label(), "side");
        assert_eq!(side.main(), own.path());
        write(side.path(), "a.txt", "changed\n");
        assert_eq!(now(&side, &Since::LastCommit).files.len(), 1);
        assert_eq!(now(&own, &Since::LastCommit).files.len(), 0);
    }
}
