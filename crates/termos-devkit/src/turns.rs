// SPDX-License-Identifier: GPL-3.0-or-later
//! What an agent did between two prompts, and taking it back (D-140).
//!
//! A turn is a snapshot when the prompt went in and one when the agent was
//! done ([`crate::snapshots`]). Each is a file of names and git's ids in
//! TermOS's state folder: nothing of the conversation.
//!
//! Undoing never destroys what is not kept. It begins with a snapshot of
//! now, and right before a file is replaced or removed, the file must still
//! be what that snapshot has. What nobody has a copy of (a file that is
//! ignored by now, one that is too large) stays where it is, and so does
//! what was there before the turn. An undo is a turn itself, so it can be
//! undone.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::changes::{DiffLine, no_file, parse_raw};
use crate::checkout::{Checkout as _, Own, private_temp};
use crate::place::{Body, Found, Mode, Place, Way, blob_id, is_aside, is_half};
use crate::snapshots::{
    Beside, Entry, Error, Glance, Held, Limits, Result, Shot, Shots, WHOSE, covers, gone, half,
    io_err, is_up, millis, now, put_file,
};

/// The most files recorded of a turn; the rest is counted.
const MOST_FILES: usize = 2000;
/// The most ignored files and folders remembered.
const MOST_IGNORED: usize = 10_000;
/// A record larger than this is not TermOS's.
const MAX_RECORD: u64 = 64 * 1024 * 1024;
/// Objects younger than this are never removed: somebody may be about to
/// name them.
const HOUR: Duration = Duration::from_secs(60 * 60);
/// How long an open turn can go on when nobody can say whether its agent is
/// still there, in milliseconds.
const DAY: i64 = 24 * 60 * 60 * 1000;
/// A file that was written a moment before something else can have the same
/// time, or an earlier one: the system's clock for files goes in steps.
const TICK: i64 = 20;
/// Who did an undo.
pub const UNDO: &str = "undo";

/// Whose turn it is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Who {
    /// `claude`, `codex`, `gemini`, `termos`.
    pub who: String,
    pub account: Option<String>,
    pub conversation: Option<String>,
    /// The CLI's own id of the turn, when it has one.
    pub turn: Option<String>,
    pub pane: Option<u64>,
    /// The socket of the TermOS server it runs in ([`Turns::asking`]).
    pub server: Option<String>,
    /// Where it works.
    pub folder: PathBuf,
}

/// What a TermOS server says of the agents in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Agents {
    /// Nobody answers there: they are gone.
    Gone,
    /// It cannot be asked now.
    Unknown,
    Run {
        /// When the server was started (Unix milliseconds).
        started: i64,
        /// Each pane with an agent in it, and since when it is that one.
        panes: BTreeMap<u64, i64>,
    },
}

/// Asks the TermOS server at a socket.
pub type AskAgents = Arc<dyn Fn(&str) -> Agents + Send + Sync>;

/// Why the files were not kept at the last prompt, or at the end of a turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Failed {
    /// When (Unix milliseconds).
    pub at: i64,
    /// [`Who::who`], when it was a prompt.
    pub who: Option<String>,
    pub conversation: Option<String>,
    /// It was the end of a turn.
    pub end: bool,
    pub why: String,
}

/// How a turn ended.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Closed {
    /// Not yet.
    #[default]
    Open,
    /// The agent said that it was done.
    Ended,
    /// It is not certain when: nobody said so before the next prompt or
    /// before the agent was gone, or it worked on after it had said so. What
    /// the user did in between is in it too.
    NextPrompt,
}

/// A file that is another one after a turn.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TurnFile {
    pub path: String,
    /// A file of the same content that was here, and is not any more.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_path: Option<String>,
    pub before: Option<Entry>,
    pub after: Option<Entry>,
    /// Lines (`None`: binary, or [`Self::uncounted`]).
    pub added: Option<u32>,
    pub removed: Option<u32>,
    /// There was no time to count them, or there are too many files.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub uncounted: bool,
    /// Without an `after`: it was there all the same, but not in the
    /// snapshot: ignored, too large or not to be read by then.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub there: bool,
}

/// What was done between two moments.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Turn {
    /// `<Unix milliseconds>-<4 hex digits>`
    pub id: String,
    /// [`Who::who`], or [`UNDO`].
    pub who: String,
    pub account: Option<String>,
    pub conversation: Option<String>,
    /// The CLI's own id of it.
    pub turn: Option<String>,
    pub pane: Option<u64>,
    /// [`Who::server`]
    #[serde(default)]
    pub server: Option<String>,
    /// The checkout.
    pub top: PathBuf,
    /// Where in it the agent worked.
    pub folder: PathBuf,
    pub before: Shot,
    pub after: Option<Shot>,
    #[serde(default)]
    pub closed: Closed,
    /// The turn that this one took back.
    pub undoes: Option<String>,
    /// Who else had a turn open here meanwhile: their changes are in it too.
    #[serde(default)]
    pub beside: Vec<String>,
    #[serde(default)]
    pub files: Vec<TurnFile>,
    /// Files that are not recorded: there are too many.
    #[serde(default)]
    pub more: usize,
    /// Ignored files that were there when it began; a folder ends in `/`.
    #[serde(default)]
    pub ignored: Vec<String>,
    /// There were more, or they were not looked at.
    #[serde(default)]
    pub ignored_cut: bool,
    /// Folders without a tracked file that were there when it began.
    #[serde(default)]
    pub folders: Vec<String>,
    #[serde(default)]
    pub folders_cut: bool,
    /// The permissions of files and folders (these end in `/`) that others
    /// could not read.
    #[serde(default)]
    pub private: BTreeMap<String, u32>,
    /// Of what was there when it began only that is left which matters for
    /// its files.
    #[serde(default)]
    pub trimmed: bool,
}

impl Turn {
    fn new(who: &Who, top: &Path, before: Shot, beside: Beside) -> Self {
        Self {
            id: new_id(),
            who: who.who.clone(),
            account: who.account.clone(),
            conversation: who.conversation.clone(),
            turn: who.turn.clone(),
            pane: who.pane,
            server: who.server.clone(),
            top: top.to_owned(),
            folder: who.folder.clone(),
            before,
            after: None,
            closed: Closed::Open,
            undoes: None,
            beside: Vec::new(),
            files: Vec::new(),
            more: 0,
            ignored: beside.ignored,
            ignored_cut: beside.ignored_cut,
            folders: beside.folders,
            folders_cut: beside.folders_cut,
            private: BTreeMap::new(),
            trimmed: false,
        }
    }

    /// Whether it is over and changed nothing.
    fn is_nothing(&self) -> bool {
        self.closed != Closed::Open && self.files.is_empty()
    }

    fn is_of(&self, conversation: &str) -> bool {
        self.who != UNDO && self.conversation.as_deref() == Some(conversation)
    }

    /// Whether something that is not in the snapshot may have been at
    /// `path` when the turn began: then the turn did not make it.
    pub fn was_there(&self, path: &str) -> bool {
        self.ignored_cut
            || self.ignored.iter().any(|i| covers(i, path))
            || self.before.left_out.iter().any(|l| l.covers(path))
    }

    /// Whether the folder `path` may have been there then, as far as it is
    /// not in the snapshot.
    fn folder_was_there(&self, path: &str) -> bool {
        self.folders_cut
            || self.was_there(path)
            || self.folders.iter().any(|f| covers(f, path))
            // Above an ignored file, or one that was left out.
            || self
                .ignored
                .iter()
                .chain(self.before.left_out.iter().map(|l| &l.path))
                .any(|i| covers(path, i))
    }

    /// Forgets what was there and has nothing to do with its files, once
    /// it gets no more of those: every list of the turns reads this.
    fn trim(&mut self) {
        if self.more > 0 || self.trimmed {
            return;
        }
        self.trimmed = true;
        let folders: HashSet<&str> = self.files.iter().flat_map(|f| around(&f.path)).collect();
        let paths: HashSet<&str> = self.files.iter().map(|f| f.path.as_str()).collect();
        let on_the_way = |p: &str| {
            let p = p.strip_suffix('/').unwrap_or(p);
            folders.contains(p) || paths.contains(p)
        };
        let beside = |p: &str| around(p).any(|a| folders.contains(a));
        let ignored = std::mem::take(&mut self.ignored);
        let ignored = ignored
            .into_iter()
            .filter(|i| on_the_way(i) || beside(i))
            .collect();
        let there = std::mem::take(&mut self.folders);
        let there = there.into_iter().filter(|f| on_the_way(f)).collect();
        self.private.retain(|p, _| on_the_way(p));
        (self.ignored, self.folders) = (ignored, there);
    }

    fn also(&mut self, who: &str) -> bool {
        let new = !self.beside.iter().any(|b| b == who);
        if new {
            self.beside.push(who.to_owned());
        }
        new
    }

    /// The objects it names.
    fn names(&self) -> impl Iterator<Item = &String> {
        [Some(&self.before), self.after.as_ref()]
            .into_iter()
            .flatten()
            .map(|s| &s.tree)
            .chain(
                self.files
                    .iter()
                    .flat_map(|f| f.before.iter().chain(&f.after))
                    .map(|e| &e.id),
            )
    }
}

fn new_id() -> String {
    use std::hash::{BuildHasher as _, Hasher as _};
    let n = std::hash::RandomState::new().build_hasher().finish();
    format!("{}-{:04x}", now(), n & 0xffff)
}

/// What an undo leaves as it is, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reason {
    /// Changed after the turn. The only one that can be overridden: the
    /// present state is kept.
    Changed,
    /// Changed just now, after the plan was made.
    Moved,
    /// There is something that TermOS has no copy of: it is ignored by now,
    /// too large, or cannot be read.
    NotKept,
    /// It was there before the turn: ignored then, or left out.
    WasThere,
    /// This is where the file, or its folder, would be.
    InTheWay(String),
    /// The earlier version is gone, or is not what it says.
    Lost,
    /// TermOS does not write to such a name.
    Name,
    /// The system said no.
    Failed(String),
}

impl std::fmt::Display for Reason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Changed => f.write_str("changed after the turn"),
            Self::Moved => f.write_str("changed just now"),
            Self::NotKept => f.write_str(
                "TermOS has no copy of what is there now (ignored, too large or not to be read)",
            ),
            Self::WasThere => f.write_str("may have been there before the turn"),
            Self::InTheWay(what) => write!(f, "{what} is in the way"),
            Self::Lost => f.write_str("the earlier version is gone"),
            Self::Name => f.write_str("TermOS does not write to such a name"),
            Self::Failed(why) => f.write_str(why),
        }
    }
}

/// A file's new content, from what is there now without the turn's lines.
#[derive(Clone, PartialEq, Eq)]
pub struct Merged {
    bytes: Vec<u8>,
    mode: String,
}

impl Merged {
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
}

impl std::fmt::Debug for Merged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Merged({} bytes)", self.bytes.len())
    }
}

/// What an undo does with a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Act {
    /// It is as it was before the turn.
    Already,
    /// It becomes what it was.
    Write,
    /// The turn made it: it goes.
    Delete,
    /// It was changed since: only what the turn changed goes.
    Merge(Merged),
    /// It stays as it is.
    Keep(Reason),
}

impl Act {
    fn acts(&self) -> bool {
        matches!(self, Self::Write | Self::Delete | Self::Merge(_))
    }
}

/// A file of a [`Plan`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    pub path: String,
    pub act: Act,
    /// What it was before the turn.
    pub before: Option<Entry>,
    /// What it is now.
    pub now: Option<Entry>,
    /// The same file by another name, where `A` and `a` are one: that one
    /// goes first.
    twin: Option<String>,
}

/// What an undo would do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub turn: Turn,
    /// The files as they are now.
    pub now: Shot,
    pub steps: Vec<Step>,
    /// Files of the turn that nobody has a record of any more.
    pub more: usize,
    /// See [`Turn::private`].
    private: BTreeMap<String, u32>,
}

impl Plan {
    /// The files it changes.
    pub fn acts(&self) -> impl Iterator<Item = &Step> {
        self.steps.iter().filter(|s| s.act.acts())
    }

    /// The files it leaves, each with the reason.
    pub fn kept(&self) -> impl Iterator<Item = (&str, &Reason)> {
        self.steps.iter().filter_map(|s| match &s.act {
            Act::Keep(why) => Some((s.path.as_str(), why)),
            _ => None,
        })
    }

    /// Those it leaves because they were changed after the turn: the user
    /// can have them taken back all the same.
    pub fn changed_since(&self) -> impl Iterator<Item = &str> {
        self.kept()
            .filter_map(|(path, why)| (*why == Reason::Changed).then_some(path))
    }
}

/// What an undo did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Undone {
    /// The undo itself. Without a file when nothing was done: then it is
    /// not kept either.
    pub turn: Turn,
    pub done: Vec<String>,
    pub kept: Vec<(String, Reason)>,
}

/// How much is kept ([`Turns::clean`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Keep {
    pub days: u32,
    /// Of each checkout.
    pub turns: usize,
    /// Of each repository.
    pub bytes: u64,
}

impl Default for Keep {
    fn default() -> Self {
        Self {
            days: 7,
            turns: 100,
            bytes: 1024 * 1024 * 1024,
        }
    }
}

/// The turns in one checkout.
pub struct Turns {
    shots: Shots,
    /// For what a turn that is still open changed.
    glance: Mutex<Glance>,
    ask: Option<AskAgents>,
}

impl std::fmt::Debug for Turns {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Turns")
            .field("shots", &self.shots)
            .finish_non_exhaustive()
    }
}

/// What may have been there when a turn began without being in its snapshot
/// ([`Turn::was_there`]), for many files.
struct There<'a> {
    names: HashSet<&'a str>,
    all: bool,
}

impl<'a> There<'a> {
    fn of(t: &'a Turn) -> Self {
        let left = t.before.left_out.iter().map(|l| l.path.as_str());
        let names: HashSet<&str> = left
            .chain(t.ignored.iter().map(String::as_str))
            .map(|n| n.strip_suffix('/').unwrap_or(n))
            .collect();
        Self {
            all: t.ignored_cut || names.contains("."),
            names,
        }
    }

    fn has(&self, path: &str) -> bool {
        self.all || self.names.contains(path) || around(path).any(|f| self.names.contains(f))
    }
}

/// Whether TermOS writes to or removes `path`, which a record names: it is
/// in the checkout, and is nothing of git's.
fn safe(path: &str) -> bool {
    let part = |p: &str| {
        // macOS does not see these characters, nor Windows a dot or a space
        // at the end.
        let seen: String = p
            .chars()
            .filter(|c| {
                !matches!(c, '\u{200c}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{206a}'..='\u{206f}' | '\u{feff}')
            })
            .collect::<String>()
            .to_lowercase();
        let seen = seen.trim_end_matches(['.', ' ']);
        !(p.is_empty() || p == "." || p == ".." || seen == ".git" || seen == "git~1")
            && !(cfg!(windows) && !windows_name(p))
    };
    !path.contains(['\0', char::REPLACEMENT_CHARACTER]) && path.split('/').all(part)
}

/// Whether Windows takes it as a file's name, and not as a device, a drive
/// or a path.
fn windows_name(part: &str) -> bool {
    let stem = part.split('.').next().unwrap_or_default().trim_end();
    let device = ["con", "prn", "aux", "nul", "conin$", "conout$"]
        .iter()
        .any(|d| stem.eq_ignore_ascii_case(d))
        || (stem.chars().count() == 4
            && stem
                .get(..3)
                .is_some_and(|s| s.eq_ignore_ascii_case("com") || s.eq_ignore_ascii_case("lpt")));
    !device && !part.contains(['\\', ':']) && !part.ends_with(['.', ' '])
}

/// The folders around a path, the innermost first.
fn around(path: &str) -> impl Iterator<Item = &str> {
    path.rmatch_indices('/').map(|(i, _)| &path[..i])
}

/// What is where a file goes.
enum Spot {
    Is(Found),
    /// This, which is no folder, is on the way.
    Behind(String),
    Unknown(String),
}

impl Turns {
    /// Of the checkout `at`. Nothing is written yet.
    pub fn open(state_dir: &Path, at: &Own) -> Result<Self> {
        Ok(Self {
            shots: Shots::open(state_dir, at)?,
            glance: Mutex::new(Glance::new()),
            ask: None,
        })
    }

    /// With a way to learn which agents are still there. Without one, an open
    /// turn is over after a day.
    #[must_use]
    pub fn asking(mut self, ask: AskAgents) -> Self {
        self.ask = Some(ask);
        self
    }

    pub fn shots(&self) -> &Shots {
        &self.shots
    }

    fn top(&self) -> &Path {
        self.shots.checkout().path()
    }

    fn folder(&self) -> PathBuf {
        self.shots.dir().join("turns")
    }

    fn file(&self, id: &str) -> PathBuf {
        self.folder().join(format!("{id}.json"))
    }

    fn save(&self, t: &Turn) -> Result<()> {
        let dir = self.folder();
        termos_core::paths::ensure_private_dir(&dir).map_err(io_err(&dir))?;
        let body = serde_json::to_vec(t).map_err(|e| Error::Invalid(e.to_string()))?;
        put_file(&self.file(&t.id), &body)
    }

    fn drop_turn(&self, id: &str) -> Result<()> {
        let file = self.file(id);
        gone(std::fs::remove_file(&file)).map_err(io_err(&file))
    }

    /// Every turn in the repository, the newest first, and the files that
    /// are none, as far as this version can tell.
    fn all(&self) -> (Vec<Turn>, Vec<PathBuf>) {
        let (mut all, mut others) = (Vec::new(), Vec::new());
        for e in std::fs::read_dir(self.folder())
            .into_iter()
            .flatten()
            .flatten()
        {
            let read = || {
                let name = e.file_name().to_string_lossy().into_owned();
                let id = name.strip_suffix(".json")?;
                let small = e
                    .metadata()
                    .is_ok_and(|m| m.is_file() && m.len() <= MAX_RECORD);
                let body = small.then(|| std::fs::read(e.path()).ok()).flatten()?;
                read_turn(&body).filter(|t| t.id == id)
            };
            match read() {
                Some(t) => all.push(t),
                None => others.push(e.path()),
            }
        }
        all.sort_by(|a, b| (b.before.at, &b.id).cmp(&(a.before.at, &a.id)));
        (all, others)
    }

    fn here(&self) -> Vec<Turn> {
        let mut all = self.all().0;
        all.retain(|t| t.top == self.top());
        all
    }

    /// The files that differ between two trees, at most `most`, and how
    /// many more there are. `of`: the second one has the files as they are
    /// now, after this turn; a file that only fell out of the snapshot, or
    /// came into it, is none of them. It is asked no more once the time is
    /// up.
    fn differ(
        &self,
        before: &str,
        after: &str,
        most: usize,
        g: Option<&Glance>,
        of: Option<(&Turn, Option<Instant>)>,
    ) -> Result<(Vec<TurnFile>, usize)> {
        let until = of.and_then(|(_, until)| until);
        let list = |more: &[&str], until| self.shots.raw(before, after, more, g, until);
        let said = list(&["--no-renames"], until)?;
        let mut raw = parse_raw(&said).0;
        let all = raw.len();
        if let Some((turn, until)) = of {
            let there = There::of(turn);
            // Where `A` and `a` are one file, the old name of a renamed one
            // still finds it: both names belong to the turn.
            let mut names: HashMap<String, usize> = HashMap::new();
            for r in &raw {
                *names.entry(r.path.to_lowercase()).or_default() += 1;
            }
            raw.retain(|r| {
                let ids = r.ids.map(|id| (!no_file(id)).then_some(id));
                is_up(until)
                    || names[&r.path.to_lowercase()] > 1
                    || !self.is_as_it_was(turn, &there, r.path, ids)
            });
        }
        // Lines are only counted of files that are shown, and not when git
        // has lost what is in one.
        let counted = (raw.len() <= MOST_FILES && all <= 4 * MOST_FILES)
            .then(|| list(&["--no-renames", "--numstat"], half(until)).ok())
            .flatten()
            .unwrap_or_default();
        let lines: HashMap<&str, (Option<u32>, Option<u32>)> = parse_raw(&counted)
            .1
            .into_iter()
            .map(|(p, a, r)| (p, (a, r)))
            .collect();
        let found = raw.len();
        let mut files: Vec<TurnFile> = raw
            .into_iter()
            .take(most)
            .map(|r| {
                let side = |i: usize| {
                    (!no_file(r.ids[i])).then(|| Entry {
                        mode: r.modes[i].to_owned(),
                        id: r.ids[i].to_owned(),
                    })
                };
                let counted = lines.get(r.path).copied();
                let (added, removed) = counted.unwrap_or_default();
                TurnFile {
                    path: r.path.to_owned(),
                    old_path: None,
                    before: side(0),
                    after: side(1),
                    added,
                    removed,
                    uncounted: counted.is_none(),
                    there: false,
                }
            })
            .collect();
        pair(&mut files);
        for f in files.iter_mut().filter(|f| f.after.is_none()) {
            f.there = matches!(
                self.spot(&f.path),
                Spot::Is(Found::File(_) | Found::Link(_))
            );
        }
        let more = found - files.len();
        Ok((files, more))
    }

    /// Whether a file that is in only one of a turn's snapshots (`ids`:
    /// before, and now) is the same as when the turn began. A folder with
    /// one new file more or less than the most is in one of them and not in
    /// the other, and so is a file that git ignores by now.
    fn is_as_it_was(
        &self,
        turn: &Turn,
        there: &There<'_>,
        path: &str,
        ids: [Option<&str>; 2],
    ) -> bool {
        let old = |f: &Found| f.touched().is_some_and(|t| t < turn.before.at - TICK);
        // One that is too large for a snapshot was in none.
        let large = |f: &Found| matches!(f, Found::File(p) if p.len > Limits::default().file);
        match ids {
            [None, Some(_)] => there.has(path) && matches!(self.spot(path), Spot::Is(f) if old(&f)),
            [Some(id), None] => match Place::reach(self.top(), path, None) {
                Ok(Way::To(p)) => p
                    .find()
                    .is_ok_and(|f| old(&f) || !large(&f) && p.holds(&f, id).unwrap_or(false)),
                _ => false,
            },
            _ => false,
        }
    }

    /// Ends a turn with the files as they are in `now`. One that changed
    /// nothing is not shown, and goes when its agent cannot go on with it.
    fn close(
        &self,
        held: &Held,
        t: &mut Turn,
        now: &Shot,
        how: Closed,
        until: Option<Instant>,
    ) -> Result<()> {
        // Of an undo that was interrupted, only what it was about to do.
        let its: Option<HashSet<&str>> =
            (t.who == UNDO).then(|| t.files.iter().map(|f| f.path.as_str()).collect());
        let most = if its.is_some() {
            usize::MAX
        } else {
            MOST_FILES
        };
        match self.differ(&t.before.tree, &now.tree, most, None, Some((t, until))) {
            Ok((mut files, more)) => {
                files.retain(|f| its.as_ref().is_none_or(|i| i.contains(f.path.as_str())));
                (t.files, t.more) = (files, more);
            }
            Err(Error::Unfinished) => return Err(Error::Unfinished),
            // What it began with is lost. An undo has written down itself
            // what it replaced; another turn has no files, and goes.
            Err(e) => tracing::warn!("what a turn changed is not known: {e}"),
        }
        t.after = Some(now.clone());
        t.closed = how;
        // An agent can go on after it said that it was done; and then it
        // matters what else was there when it began.
        if t.who == UNDO || t.conversation.is_none() {
            if t.is_nothing() {
                return self.drop_turn(&t.id);
            }
            t.trim();
        }
        self.save(t)?;
        self.keep_files(held, t, until);
        Ok(())
    }

    /// A commit has them now, perhaps; the user can still amend that.
    fn keep_files(&self, held: &Held, t: &Turn, until: Option<Instant>) {
        let ids: BTreeSet<String> = t
            .files
            .iter()
            .flat_map(|f| f.before.iter().chain(&f.after))
            .map(|e| e.id.clone())
            .collect();
        if let Err(e) = self.shots.keep(held, &ids, until) {
            tracing::warn!("a turn's files are not all kept: {e}");
        }
    }

    /// Whether the agent of an open turn is gone, and nobody said so.
    fn is_over(&self, t: &Turn, failed: Option<&Failed>) -> bool {
        // Its end came, and could not be kept.
        let ended = |f: &Failed| {
            f.end
                && f.at >= t.before.at
                && f.conversation.is_some()
                && f.conversation == t.conversation
        };
        if failed.is_some_and(ended) {
            return true;
        }
        let said = match (&t.server, &self.ask) {
            (Some(s), Some(ask)) => ask(s),
            _ => Agents::Unknown,
        };
        match said {
            Agents::Gone => true,
            Agents::Unknown => now() - t.before.at > DAY,
            Agents::Run { started, panes } => {
                t.before.at < started
                    // TermOS's own agent has no such pane: it says itself
                    // when its window goes.
                    || t.pane.is_some_and(|p| {
                        panes.get(&p).is_none_or(|since| t.before.at < *since)
                    })
            }
        }
    }

    /// A prompt went in. `None`: that is known already (the same turn of
    /// the same conversation). Of `l`, only the time should be another than
    /// usual: [`Self::plan`] takes its snapshot with the usual sizes.
    pub fn begin(&self, who: &Who, l: &Limits) -> Result<Option<Turn>> {
        let done = self.begin_one(who, l, false);
        self.note(done, Some(who), who.conversation.as_deref())
    }

    /// The agent goes on without a prompt. `None`: its turn is still open.
    pub fn go_on(&self, who: &Who, l: &Limits) -> Result<Option<Turn>> {
        let done = self.begin_one(who, l, true);
        self.note(done, Some(who), who.conversation.as_deref())
    }

    fn begin_one(&self, who: &Who, l: &Limits, goes_on: bool) -> Result<Option<Turn>> {
        let until = l.until();
        let held = self.shots.lock(until)?;
        let mut here = self.here();
        let same = |t: &Turn| {
            t.who == who.who && t.conversation.is_some() && t.conversation == who.conversation
        };
        let open = |t: &Turn| t.closed == Closed::Open;
        if who.turn.is_some() && here.iter().any(|t| same(t) && t.turn == who.turn)
            || goes_on && here.iter().any(|t| same(t) && open(t))
        {
            return Ok(None);
        }
        for t in here.iter().filter(|t| open(t)) {
            self.clear_up(t);
        }
        // At the same time: both wait for git, which can be slow to start.
        let begun = Instant::now();
        let (now, beside) = std::thread::scope(|s| {
            let beside = s.spawn(|| self.shots.beside(MOST_IGNORED, until));
            let now = self.shots.take_in(&held, l, until);
            let beside = beside.join();
            (now, beside.unwrap_or_else(|e| std::panic::resume_unwind(e)))
        });
        let (now, known) = now?;
        if let Err(Error::Unfinished) = &beside {
            // The files were read by then: it did not wait for those.
            self.shots.note_slow(begun, l);
        }
        let beside = beside?;
        let mut new = Turn::new(who, self.top(), now, beside);
        new.private = known.private;
        let failed = self.last_failure();
        for t in &mut here {
            // An undo that is still open was interrupted: they have the lock.
            if open(t) && (same(t) || t.who == UNDO || self.is_over(t, failed.as_ref())) {
                self.close(&held, t, &new.before, Closed::NextPrompt, until)?;
            } else if open(t) {
                // Another agent, also in the same pane: one can start the
                // other there, and goes on afterwards.
                new.also(&t.who);
                if t.also(&who.who) {
                    self.save(t)?;
                }
            }
            // It gets no more files now.
            if same(t) && t.is_nothing() {
                self.drop_turn(&t.id)?;
            } else if same(t) && !t.trimmed && t.more == 0 {
                t.trim();
                self.save(t)?;
            }
        }
        self.save(&new)?;
        Ok(Some(new))
    }

    /// The agent of this conversation is done. `None`: it changed nothing.
    ///
    /// Without a turn that is open it worked on after it had said that it was
    /// done (a hook of the user's sent it back to work, say): then that is
    /// a part of its last turn here.
    pub fn end(&self, conversation: Option<&str>, l: &Limits) -> Result<Option<Turn>> {
        self.end_one(conversation, l, true)
    }

    /// The conversation is over: its turn too, when one is open.
    pub fn leave(&self, conversation: Option<&str>, l: &Limits) -> Result<Option<Turn>> {
        self.end_one(conversation, l, false)
    }

    /// The open turns of a conversation, or when it has none and `worked`, the
    /// place of its last one.
    fn turns_of(
        here: &[Turn],
        conversation: Option<&str>,
        worked: bool,
    ) -> (Vec<Turn>, Option<usize>) {
        let open: Vec<Turn> = here
            .iter()
            .filter(|t| t.closed == Closed::Open && t.who != UNDO)
            .filter(|t| t.conversation.as_deref() == conversation)
            .cloned()
            .collect();
        let last = conversation
            .filter(|_| worked && open.is_empty())
            .and_then(|c| here.iter().position(|t| t.is_of(c)));
        (open, last)
    }

    fn end_one(
        &self,
        conversation: Option<&str>,
        l: &Limits,
        worked: bool,
    ) -> Result<Option<Turn>> {
        // Without one it is of no matter whether anything can be kept.
        let here = self.here();
        let (open, last) = Self::turns_of(&here, conversation, worked);
        // Its last prompt could not be kept: what came after it is no part of
        // an earlier turn.
        let since = |t: &Turn| {
            self.last_failure().is_some_and(|f| {
                !f.end && f.at >= t.before.at && f.conversation.as_deref() == conversation
            })
        };
        if open.is_empty() && last.is_none_or(|i| since(&here[i])) {
            return Ok(None);
        }
        let done = self.end_in(conversation, l, worked);
        self.note(done, None, conversation)
    }

    fn end_in(&self, conversation: Option<&str>, l: &Limits, worked: bool) -> Result<Option<Turn>> {
        let until = l.until();
        let held = self.shots.lock(until)?;
        let here = self.here();
        let (mut open, last) = Self::turns_of(&here, conversation, worked);
        if let Some(i) = last {
            return self.go_past(&held, here, i, l, until);
        }
        if open.is_empty() {
            return Ok(None);
        }
        let now = self.shots.take_in(&held, l, until)?.0;
        let failed = self.last_failure();
        for t in &mut open {
            // A prompt that could not be kept came in between.
            let how = match &failed {
                Some(f) if f.at >= t.before.at => Closed::NextPrompt,
                _ => Closed::Ended,
            };
            self.close(&held, t, &now, how, until)?;
        }
        Ok(open.into_iter().find(|t| !t.files.is_empty()))
    }

    /// The turn `here[i]`, which has ended, goes on until now.
    fn go_past(
        &self,
        held: &Held,
        mut here: Vec<Turn>,
        i: usize,
        l: &Limits,
        until: Option<Instant>,
    ) -> Result<Option<Turn>> {
        let now = self.shots.take_in(held, l, until)?.0;
        let mut turn = here.remove(i);
        let ended = turn.after.as_ref().map_or(turn.before.at, |a| a.at);
        if turn.after.as_ref().is_some_and(|a| a.tree == now.tree) {
            return Ok(None);
        }
        if turn.trimmed {
            // What else was there is not known any more.
            (turn.ignored_cut, turn.folders_cut) = (true, true);
        }
        let of = Some((&turn, until));
        let (files, more) = self.differ(&turn.before.tree, &now.tree, MOST_FILES, None, of)?;
        if files.is_empty() {
            // Undone meanwhile: the undo has its files.
            return Ok(None);
        }
        (turn.files, turn.more) = (files, more);
        turn.after = Some(now);
        turn.closed = Closed::NextPrompt;
        for t in &mut here {
            // Who worked since it had ended.
            let open = t.closed == Closed::Open;
            if !open && t.after.as_ref().is_none_or(|a| a.at < ended) {
                continue;
            }
            turn.also(&t.who);
            if t.who != UNDO && t.also(&turn.who) {
                self.save(t)?;
            }
        }
        self.save(&turn)?;
        self.keep_files(held, &turn, until);
        Ok(Some(turn))
    }

    /// Ends the open turns whose agents are gone, so that what the user does
    /// from now on is not in them.
    pub fn end_abandoned(&self) -> Result<()> {
        let over = |f: Option<&Failed>| {
            let mut here = self.here();
            here.retain(|t| t.closed == Closed::Open && t.who != UNDO && self.is_over(t, f));
            here
        };
        if over(self.last_failure().as_ref()).is_empty() {
            return Ok(());
        }
        // Whoever has the lock may be ending them.
        let held = self.shots.lock(Some(Instant::now()))?;
        let mut over = over(self.last_failure().as_ref());
        if over.is_empty() {
            return Ok(());
        }
        let now = self.shots.take_in(&held, &Limits::default(), None)?.0;
        for t in &mut over {
            self.close(&held, t, &now, Closed::NextPrompt, None)?;
        }
        Ok(())
    }

    fn failure(&self) -> PathBuf {
        self.shots
            .dir()
            .join(format!("failed-{}.json", self.shots.name()))
    }

    fn last_failure(&self) -> Option<Failed> {
        serde_json::from_slice(&std::fs::read(self.failure()).ok()?).ok()
    }

    /// Why the files were not kept the last time, when that was in the last
    /// so many days; `None`: they were.
    pub fn failed(&self, days: u16) -> Option<Failed> {
        let oldest = now() - i64::from(days) * DAY;
        self.last_failure().filter(|f| f.at >= oldest)
    }

    /// Writes down that something was not kept, for the window and the list.
    /// `who`: at a prompt.
    fn note<T>(&self, done: Result<T>, who: Option<&Who>, conversation: Option<&str>) -> Result<T> {
        match &done {
            Ok(_) => {
                let _ = std::fs::remove_file(self.failure());
            }
            Err(e) => {
                let f = Failed {
                    at: now(),
                    who: who.map(|w| w.who.clone()),
                    conversation: conversation.map(str::to_owned),
                    end: who.is_none(),
                    why: e.to_string(),
                };
                // Without its folder there is nothing to be done.
                let _ = serde_json::to_vec(&f).map(|b| put_file(&self.failure(), &b));
            }
        }
        done
    }

    /// The turns in this checkout, the newest first. What one that is open
    /// changed so far is worked out now.
    pub fn list(&self) -> Vec<Turn> {
        let mut here = self.here();
        here.retain(|t| !t.is_nothing());
        if here.iter().any(|t| t.closed == Closed::Open) {
            let mut g = self
                .glance
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let now = self.shots.glance(&mut g);
            for t in here.iter_mut().filter(|t| t.closed == Closed::Open) {
                let files = now.as_ref().map_err(ToString::to_string).and_then(|n| {
                    self.differ(
                        &t.before.tree,
                        &n.tree,
                        MOST_FILES,
                        Some(&g),
                        Some((t, None)),
                    )
                    .map_err(|e| e.to_string())
                });
                match files {
                    Ok((files, more)) => (t.files, t.more) = (files, more),
                    Err(e) => tracing::warn!("what an open turn changed is not known: {e}"),
                }
            }
        }
        here
    }

    /// [`Self::list`] without those that are older than so many days, which
    /// the next cleaning removes.
    pub fn list_of(&self, days: u16) -> Vec<Turn> {
        let oldest = now() - i64::from(days) * DAY;
        let mut list = self.list();
        list.retain(|t| t.before.at >= oldest);
        list
    }

    /// The last turn of an agent here, without what it changed so far.
    pub fn last(&self) -> Option<Turn> {
        let mut here = self.here().into_iter();
        here.find(|t| t.who != UNDO && !t.is_nothing())
    }

    /// How a file of [`Self::list`] was changed.
    pub fn diff(&self, f: &TurnFile) -> Result<Vec<DiffLine>> {
        let g = self
            .glance
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let id = |e: &Option<Entry>| e.as_ref().map(|e| e.id.clone());
        self.shots
            .diff(id(&f.before).as_deref(), id(&f.after).as_deref(), Some(&g))
    }

    /// What is another one now than when `turn` began, whoever did it, and
    /// how many files more. `g` has the present ones, for
    /// [`Shots::diff`].
    pub fn since(&self, turn: &Turn, g: &mut Glance) -> Result<(Vec<TurnFile>, usize)> {
        let now = self.shots.glance(g)?;
        let of = Some((turn, None));
        self.differ(&turn.before.tree, &now.tree, MOST_FILES, Some(g), of)
    }

    /// What is at `path`.
    fn spot(&self, path: &str) -> Spot {
        match Place::reach(self.top(), path, None) {
            Ok(Way::To(p)) => match p.find() {
                Ok(f) => Spot::Is(f),
                Err(e) => Spot::Unknown(e.to_string()),
            },
            Ok(Way::Missing) => Spot::Is(Found::Nothing),
            Ok(Way::Blocked(by)) => Spot::Behind(by),
            Err(e) => Spot::Unknown(e.to_string()),
        }
    }
}

/// Reads a turn's record.
fn read_turn(body: &[u8]) -> Option<Turn> {
    serde_json::from_slice(body).ok()
}

/// Notes which new file has the content of one that is gone, when there is
/// only one of each.
fn pair(files: &mut [TurnFile]) {
    let mut gone: HashMap<String, Option<String>> = HashMap::new();
    let mut new: HashMap<String, usize> = HashMap::new();
    for f in files.iter() {
        match (&f.before, &f.after) {
            (Some(b), None) => {
                gone.entry(b.id.clone())
                    .and_modify(|p| *p = None)
                    .or_insert_with(|| Some(f.path.clone()));
            }
            (None, Some(a)) => *new.entry(a.id.clone()).or_default() += 1,
            _ => {}
        }
    }
    for f in files.iter_mut().filter(|f| f.before.is_none()) {
        if let Some(a) = &f.after
            && new.get(&a.id) == Some(&1)
        {
            f.old_path = gone.get(&a.id).cloned().flatten();
        }
    }
}

// ---------------------------------------------------------------- undo

impl Turns {
    /// What taking `turn` back would do, or only these files of it. The
    /// present state is kept first.
    pub fn plan(&self, turn: &Turn, only: Option<&[String]>) -> Result<Plan> {
        if turn.top != self.top() {
            return Err(Error::Invalid(format!(
                "this turn was in {}",
                turn.top.display()
            )));
        }
        let held = self.shots.lock(None)?;
        self.clear_up(turn);
        let (shot, known) = self.shots.take_in(&held, &Limits::default(), None)?;
        let (mut files, mut more) = (turn.files.clone(), turn.more);
        let open = turn.closed == Closed::Open;
        let after = if open {
            Some(&shot)
        } else {
            turn.after.as_ref().filter(|_| more > 0)
        };
        if let Some(after) = after {
            let of = Some((turn, None));
            match self.differ(&turn.before.tree, &after.tree, usize::MAX, None, of) {
                Ok(all) => (files, more) = all,
                Err(e) if open => return Err(e),
                // Then those that are on record.
                Err(e) => tracing::warn!("a turn's other files are not known: {e}"),
            }
        }
        if open && turn.who == UNDO {
            // Interrupted: only what it was about to do.
            files.retain(|f| turn.files.iter().any(|t| t.path == f.path));
        }
        if let Some(only) = only {
            // One that was only renamed goes back to where it was.
            let old: HashSet<String> = files
                .iter()
                .filter(|f| only.contains(&f.path))
                .filter_map(|f| f.old_path.clone())
                .collect();
            files.retain(|f| only.contains(&f.path) || old.contains(&f.path));
            more = 0;
        }
        let present = self.shots.files(&shot.tree)?;
        let mut steps: Vec<Step> = files
            .iter()
            .map(|f| {
                let now = present.get(&f.path);
                Step {
                    path: f.path.clone(),
                    act: self.act(turn, f, now),
                    before: f.before.clone(),
                    now: now.cloned(),
                    twin: None,
                }
            })
            .collect();
        self.find_twins(&mut steps);
        self.merge(&files, &mut steps)?;
        // Better said now than after the question.
        let ids: BTreeSet<String> = steps
            .iter()
            .filter(|s| s.act == Act::Write)
            .filter_map(|s| s.before.as_ref().map(|e| e.id.clone()))
            .collect();
        let lost = self.shots.lost(&ids)?;
        for s in steps.iter_mut().filter(|s| s.act == Act::Write) {
            if s.before.as_ref().is_some_and(|e| lost.contains(&e.id)) {
                s.act = Act::Keep(Reason::Lost);
            }
        }
        self.settle(&mut steps);
        Ok(Plan {
            turn: turn.clone(),
            now: shot,
            steps,
            more,
            private: known.private,
        })
    }

    /// What to do with one file, by itself. One that was changed since is
    /// [`Reason::Changed`] here.
    fn act(&self, turn: &Turn, f: &TurnFile, now: Option<&Entry>) -> Act {
        let known = |e: &Option<Entry>| {
            e.as_ref()
                .is_none_or(|e| matches!(e.mode.as_str(), "100644" | "100755" | "120000"))
        };
        if !safe(&f.path) || !known(&f.before) || !known(&f.after) {
            return Act::Keep(Reason::Name);
        }
        match (self.spot(&f.path), now) {
            (Spot::Unknown(why), _) => return Act::Keep(Reason::Failed(why)),
            (Spot::Behind(what), Some(_)) => return Act::Keep(Reason::InTheWay(what)),
            (Spot::Is(Found::File(_) | Found::Link(_) | Found::Other), None) => {
                return Act::Keep(Reason::NotKept);
            }
            (Spot::Is(Found::File(_)), Some(e)) if e.mode != "120000" => {}
            (Spot::Is(Found::Link(_)), Some(e)) if e.mode == "120000" => {}
            (_, Some(_)) => return Act::Keep(Reason::Moved),
            (_, None) => {}
        }
        if now == f.before.as_ref() {
            return Act::Already;
        }
        if f.before.is_none() && turn.was_there(&f.path) {
            return Act::Keep(Reason::WasThere);
        }
        if turn.closed != Closed::Open && now != f.after.as_ref() {
            return Act::Keep(Reason::Changed);
        }
        match f.before {
            Some(_) => Act::Write,
            None => Act::Delete,
        }
    }

    /// Where `A` and `a` are one file, a file that got its name back from
    /// one that goes is not in the way.
    fn find_twins(&self, steps: &mut [Step]) {
        if !self.shots.ignores_case() {
            return;
        }
        let going: HashMap<String, String> = steps
            .iter()
            .filter(|s| s.act == Act::Delete)
            .map(|s| (s.path.to_lowercase(), s.path.clone()))
            .collect();
        for s in steps.iter_mut() {
            if s.act == Act::Keep(Reason::NotKept) && s.before.is_some() {
                s.twin = going.get(&s.path.to_lowercase()).cloned();
                if s.twin.is_some() {
                    s.act = Act::Write;
                }
            }
        }
    }

    /// Takes the turn's lines out of the files that were changed since,
    /// where they can be told apart.
    fn merge(&self, files: &[TurnFile], steps: &mut [Step]) -> Result<()> {
        let text = |e: &Option<Entry>| e.as_ref().filter(|e| e.mode != "120000").cloned();
        let mut todo = Vec::new();
        for (f, s) in files.iter().zip(steps.iter_mut()) {
            if s.act == Act::Keep(Reason::Changed)
                && let (Some(b), Some(a), Some(n)) = (text(&f.before), text(&f.after), text(&s.now))
            {
                todo.push((b, a, n, s));
            }
        }
        if todo.is_empty() {
            return Ok(());
        }
        let ids = todo
            .iter()
            .flat_map(|(b, a, n, _)| [b.id.clone(), a.id.clone(), n.id.clone()])
            .collect();
        let dir = private_temp("termos-undo-")?;
        let there = self.shots.contents(&ids, dir.path())?;
        for (b, a, n, s) in todo {
            let (Some(before), Some(after), Some(now)) =
                (there.get(&b.id), there.get(&a.id), there.get(&n.id))
            else {
                continue;
            };
            let Some(bytes) = self.shots.merge(now, after, before)? else {
                continue;
            };
            let mode = if n.mode == a.mode {
                b.mode
            } else {
                n.mode.clone()
            };
            let id = blob_id(bytes.len() as u64, bytes.as_slice(), &n.id);
            s.act = if mode == n.mode && id.is_ok_and(|id| id == n.id) {
                Act::Already
            } else {
                Act::Merge(Merged { bytes, mode })
            };
        }
        Ok(())
    }

    /// What is in the folder `path` that would not go with `going`; its
    /// folders are noted in `inside`.
    fn stays_in(
        &self,
        path: &str,
        going: &HashSet<String>,
        inside: &mut Vec<String>,
    ) -> Option<String> {
        let entries = match std::fs::read_dir(self.top().join(path)) {
            Ok(e) => e,
            Err(_) => return Some(path.to_owned()),
        };
        for e in entries {
            let Ok(e) = e else {
                return Some(path.to_owned());
            };
            let name = format!("{path}/{}", e.file_name().to_string_lossy());
            if e.file_type().is_ok_and(|t| t.is_dir() && !t.is_symlink()) {
                if let Some(stays) = self.stays_in(&name, going, inside) {
                    return Some(stays);
                }
            } else if !going.contains(&name) {
                return Some(name);
            }
        }
        inside.push(path.to_owned());
        None
    }

    /// Leaves what cannot be done because of what stays: a file whose place
    /// a folder has that keeps something, one whose folder is a file.
    fn settle(&self, steps: &mut [Step]) {
        let going: HashSet<String> = steps
            .iter()
            .filter(|s| s.act == Act::Delete)
            .map(|s| s.path.clone())
            .collect();
        for s in steps.iter_mut() {
            if !matches!(s.act, Act::Write | Act::Merge(_)) {
                continue;
            }
            let why = match self.spot(&s.path) {
                Spot::Behind(by) if !going.contains(&by) => Some(Reason::InTheWay(by)),
                Spot::Is(Found::Folder) => self
                    .stays_in(&s.path, &going, &mut Vec::new())
                    .map(Reason::InTheWay),
                Spot::Unknown(why) => Some(Reason::Failed(why)),
                _ if s.twin.as_ref().is_some_and(|t| !going.contains(t)) => Some(Reason::NotKept),
                _ => None,
            };
            if let Some(why) = why {
                s.act = Act::Keep(why);
            }
        }
        // Half of it helps nobody: where the old file cannot come back,
        // what the turn put in its place stays.
        let kept: Vec<(String, Option<String>)> = steps
            .iter()
            .filter(|s| s.before.is_some() && matches!(s.act, Act::Keep(_)))
            .map(|s| (s.path.clone(), s.twin.clone()))
            .collect();
        for (path, twin) in kept {
            for s in steps.iter_mut().filter(|s| s.act == Act::Delete) {
                let below = s.path.len() > path.len() && covers(&path, &s.path);
                if below || twin.as_ref() == Some(&s.path) {
                    s.act = Act::Keep(Reason::InTheWay(path.clone()));
                }
            }
        }
    }

    /// Whether what is at a step's place is what the plan's snapshot has.
    fn still(&self, s: &Step) -> Result<Found, Reason> {
        let failed = |e: std::io::Error| Reason::Failed(e.to_string());
        let place = match Place::reach(self.top(), &s.path, None).map_err(failed)? {
            Way::To(p) => p,
            Way::Missing | Way::Blocked(_) if s.now.is_none() => return Ok(Found::Nothing),
            Way::Missing | Way::Blocked(_) => return Err(Reason::Moved),
        };
        let found = place.find().map_err(failed)?;
        let Some(now) = &s.now else {
            // What is in the way goes first, when it may ([`Self::settle`]).
            return match found {
                Found::Nothing | Found::Folder => Ok(Found::Nothing),
                _ if s.twin.is_some() => Ok(Found::Nothing),
                _ => Err(Reason::NotKept),
            };
        };
        let kind = match &found {
            Found::File(p) => {
                let runs = p.mode & 0o100 != 0;
                now.mode != "120000"
                    && (!self.shots.knows_programs() || runs == (now.mode == "100755"))
            }
            Found::Link(_) => now.mode == "120000",
            _ => false,
        };
        if kind && place.holds(&found, &now.id).map_err(failed)? {
            Ok(found)
        } else {
            Err(Reason::Moved)
        }
    }

    /// Does what the plan says. `anyway`: these files too, though they were
    /// changed after the turn ([`Reason::Changed`], no other).
    pub fn undo(&self, plan: &Plan, anyway: &BTreeSet<String>) -> Result<Undone> {
        if plan.turn.top != self.top() {
            return Err(Error::Invalid("this turn was in another folder".into()));
        }
        let held = self.shots.lock(None)?;
        let mut steps = plan.steps.clone();
        for s in &mut steps {
            if s.act == Act::Keep(Reason::Changed) && anyway.contains(&s.path) {
                s.act = if s.before.is_some() {
                    Act::Write
                } else {
                    Act::Delete
                };
            }
            // The plan is the caller's.
            if s.act.acts() && !safe(&s.path) {
                s.act = Act::Keep(Reason::Name);
            }
        }
        self.find_twins(&mut steps);
        // What is to be written, each checked against its id.
        let temp = private_temp("termos-undo-")?;
        let ids = steps
            .iter()
            .filter(|s| s.act == Act::Write)
            .filter_map(|s| s.before.as_ref().map(|e| e.id.clone()))
            .collect();
        let there = self.shots.contents(&ids, temp.path())?;
        let mut to: HashMap<String, (Entry, PathBuf)> = HashMap::new();
        for (i, s) in steps.iter_mut().enumerate() {
            match &s.act {
                Act::Write => match s.before.as_ref().map(|e| (e, there.get(&e.id))) {
                    Some((e, Some(file))) => {
                        to.insert(s.path.clone(), (e.clone(), file.clone()));
                    }
                    _ => s.act = Act::Keep(Reason::Lost),
                },
                Act::Merge(m) => {
                    let file = temp.path().join(format!("merged-{i}"));
                    std::fs::write(&file, &m.bytes).map_err(io_err(&file))?;
                    let like = s.now.as_ref().map_or("", |e| e.id.as_str());
                    let id = blob_id(m.bytes.len() as u64, m.bytes.as_slice(), like)
                        .map_err(io_err(&file))?;
                    let mode = m.mode.clone();
                    to.insert(s.path.clone(), (Entry { mode, id }, file));
                }
                _ => {}
            }
        }
        // What is replaced must be what the snapshot has, and TermOS's own
        // to give back.
        let now_ids = steps
            .iter()
            .filter(|s| s.act.acts())
            .filter_map(|s| s.now.as_ref().map(|e| e.id.clone()))
            .collect();
        let not_kept = self.shots.keep(&held, &now_ids, None)?;
        let mut found: HashMap<String, Found> = HashMap::new();
        for s in steps.iter_mut().filter(|s| s.act.acts()) {
            let is = if s.now.as_ref().is_some_and(|e| not_kept.contains(&e.id)) {
                Err(Reason::NotKept)
            } else {
                self.still(s)
            };
            match is {
                Ok(f) => {
                    found.insert(s.path.clone(), f);
                }
                Err(why) => s.act = Act::Keep(why),
            }
        }
        self.settle(&mut steps);
        let mut turn = self.record_undo(plan, &steps, &to, &found)?;
        self.carry_out(&plan.turn, &mut steps, &to, &found);

        let done: HashSet<&str> = steps
            .iter()
            .filter(|s| s.act.acts())
            .map(|s| s.path.as_str())
            .collect();
        turn.files.retain(|f| done.contains(f.path.as_str()));
        turn.closed = Closed::Ended;
        if turn.files.is_empty() {
            self.drop_turn(&turn.id)?;
        } else {
            // It is done; a snapshot that fails now does not undo that.
            match self.shots.take_in(&held, &Limits::default(), None) {
                Ok((after, _)) => {
                    self.count_lines(&mut turn, &after);
                    turn.after = Some(after);
                }
                Err(e) => tracing::warn!("no snapshot after an undo: {e}"),
            }
            let ids = turn.names().cloned().collect();
            if let Err(e) = self.shots.keep(&held, &ids, None) {
                tracing::warn!("an undo's files are not all kept: {e}");
            }
            turn.trim();
            self.save(&turn)?;
        }
        let mut undone = Undone {
            turn,
            done: Vec::new(),
            kept: Vec::new(),
        };
        for s in steps {
            match s.act {
                Act::Already => {}
                Act::Keep(why) => undone.kept.push((s.path, why)),
                _ => undone.done.push(s.path),
            }
        }
        Ok(undone)
    }

    /// Removes what an undo which was interrupted left lying: the file it was
    /// writing, and the one it was changing places with. But that one can be
    /// somebody else's: then it stays, for nobody has a copy.
    fn clear_up(&self, t: &Turn) {
        if t.who != UNDO || t.closed != Closed::Open {
            return;
        }
        let kept = |p: &Place| -> std::io::Result<bool> {
            let id = p.id(&p.find()?, &t.before.tree)?;
            let mut its = t.files.iter().flat_map(|f| f.before.iter().chain(&f.after));
            Ok(id.is_some_and(|id| its.any(|e| e.id == id)))
        };
        let folder = |f: &TurnFile| f.path.rfind('/').map_or(0, |i| i + 1);
        let folders: BTreeSet<&str> = t.files.iter().map(|f| &f.path[..folder(f)]).collect();
        for folder in folders {
            let inside = std::fs::read_dir(self.top().join(folder));
            for e in inside.into_iter().flatten().flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                let path = format!("{folder}{name}");
                if (is_half(&name) || is_aside(&name))
                    && safe(&path)
                    && let Ok(Way::To(p)) = Place::reach(self.top(), &path, None)
                    && (is_half(&name) || kept(&p).unwrap_or(false))
                {
                    let _ = p.remove_now();
                }
            }
        }
    }

    /// Writes down what an undo is about to do, in case it is interrupted:
    /// what it replaces stays kept.
    fn record_undo(
        &self,
        plan: &Plan,
        steps: &[Step],
        to: &HashMap<String, (Entry, PathBuf)>,
        found: &HashMap<String, Found>,
    ) -> Result<Turn> {
        let who = Who {
            who: UNDO.to_owned(),
            folder: plan.turn.folder.clone(),
            ..Who::default()
        };
        let beside = self.shots.beside(MOST_IGNORED, None)?;
        let mut turn = Turn::new(&who, self.top(), plan.now.clone(), beside);
        turn.undoes = Some(plan.turn.id.clone());
        turn.private.clone_from(&plan.private);
        for s in steps.iter().filter(|s| s.act.acts()) {
            if let Some(Found::File(p)) = found.get(&s.path)
                && cfg!(unix)
            {
                turn.private.insert(s.path.clone(), p.mode);
            }
            turn.files.push(TurnFile {
                path: s.path.clone(),
                before: s.now.clone(),
                after: to.get(&s.path).map(|(e, _)| e.clone()),
                ..TurnFile::default()
            });
        }
        if turn.files.is_empty() {
            return Ok(turn);
        }
        for t in &mut self.here() {
            if t.closed == Closed::Open && t.who != UNDO {
                turn.also(&t.who);
                if t.also(UNDO) {
                    self.save(t)?;
                }
            }
        }
        self.save(&turn)?;
        Ok(turn)
    }

    fn count_lines(&self, turn: &mut Turn, after: &Shot) {
        let trees = (&turn.before.tree, &after.tree);
        let Ok((files, _)) = self.differ(trees.0, trees.1, usize::MAX, None, None) else {
            return;
        };
        let lines: HashMap<&str, &TurnFile> = files.iter().map(|f| (f.path.as_str(), f)).collect();
        for f in &mut turn.files {
            if let Some(l) = lines.get(f.path.as_str()) {
                (f.added, f.removed, f.uncounted) = (l.added, l.removed, l.uncounted);
            }
        }
        pair(&mut turn.files);
    }

    /// Changes the files. What does not work becomes [`Act::Keep`].
    fn carry_out(
        &self,
        undone: &Turn,
        steps: &mut [Step],
        to: &HashMap<String, (Entry, PathBuf)>,
        found: &HashMap<String, Found>,
    ) {
        let going: HashSet<String> = steps
            .iter()
            .filter(|s| s.act == Act::Delete)
            .map(|s| s.path.clone())
            .collect();
        let mut order: Vec<usize> = (0..steps.len()).collect();
        // Deletions first, the innermost first: they make room.
        order.sort_by(|a, b| steps[*b].path.cmp(&steps[*a].path));
        for i in order.iter().copied() {
            if steps[i].act != Act::Delete {
                continue;
            }
            let was = found.get(&steps[i].path).unwrap_or(&Found::Nothing);
            if let Err(why) = self.remove(&steps[i].path, was) {
                steps[i].act = Act::Keep(why);
            }
        }
        let mut folders: Vec<String> = Vec::new();
        for s in steps.iter().filter(|s| matches!(s.act, Act::Write)) {
            // Empty by now, when everything in it was to go.
            let mut inside = Vec::new();
            if matches!(self.spot(&s.path), Spot::Is(Found::Folder))
                && self
                    .stays_in(&s.path, &HashSet::new(), &mut inside)
                    .is_none()
            {
                folders.extend(inside);
            }
        }
        folders.extend(self.made_folders(undone, &going));
        folders.sort_by_key(|f| (Reverse(f.matches('/').count()), f.clone()));
        folders.dedup();
        for f in folders {
            if let Ok(Way::To(p)) = Place::reach(self.top(), &f, None) {
                // It stays when there is something in it.
                let _ = p.remove_folder();
            }
        }
        for i in order.into_iter().rev() {
            if !matches!(steps[i].act, Act::Write | Act::Merge(_)) {
                continue;
            }
            let path = &steps[i].path;
            let done = match (to.get(path), found.get(path)) {
                (Some((e, file)), Some(was)) => self.write(path, e, file, was, &undone.private),
                _ => Err(Reason::Lost),
            };
            if let Err(why) = done {
                steps[i].act = Act::Keep(why);
            }
        }
    }

    /// The folders around deleted files that the turn made: they were not
    /// there when it began.
    fn made_folders(&self, turn: &Turn, going: &HashSet<String>) -> Vec<String> {
        if going.is_empty() || turn.folders_cut || turn.ignored_cut {
            return Vec::new();
        }
        let Ok(before) = self.shots.files(&turn.before.tree) else {
            return Vec::new();
        };
        let had: HashSet<&str> = before.keys().flat_map(|p| around(p)).collect();
        going
            .iter()
            .flat_map(|p| around(p))
            .filter(|f| !had.contains(f) && !turn.folder_was_there(f))
            .map(str::to_owned)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    fn remove(&self, path: &str, was: &Found) -> Result<(), Reason> {
        let failed = |e: std::io::Error| Reason::Failed(e.to_string());
        match Place::reach(self.top(), path, None).map_err(failed)? {
            Way::To(p) if p.remove_found(was).map_err(failed)? => Ok(()),
            _ => Err(Reason::Moved),
        }
    }

    fn write(
        &self,
        path: &str,
        e: &Entry,
        from: &Path,
        was: &Found,
        private: &BTreeMap<String, u32>,
    ) -> Result<(), Reason> {
        let failed = |e: std::io::Error| Reason::Failed(e.to_string());
        let place = match Place::reach(self.top(), path, Some(private)).map_err(failed)? {
            Way::To(p) => p,
            Way::Missing => return Err(Reason::Moved),
            Way::Blocked(by) => return Err(Reason::InTheWay(by)),
        };
        let body = if e.mode == "120000" {
            Body::Link(from)
        } else {
            let runs = e.mode == "100755";
            let is = match was {
                Found::File(p) => Some(p.mode & 0o777),
                _ => None,
            };
            Body::File(
                from,
                match private.get(path).copied().or(is) {
                    Some(m) if !self.shots.knows_programs() => Mode::Exactly(m),
                    // Whoever may read a program may run it.
                    Some(m) if runs => Mode::Exactly(m | (m & 0o444) >> 2),
                    Some(m) => Mode::Exactly(m & !0o111),
                    None => Mode::New(runs),
                },
            )
        };
        match place.put(body, was) {
            Ok(true) => Ok(()),
            Ok(false) => Err(match place.find() {
                Ok(Found::Folder) => Reason::InTheWay(path.to_owned()),
                _ => Reason::Moved,
            }),
            Err(e) => Err(failed(e)),
        }
    }
}

// ---------------------------------------------------------------- cleaning

/// Whether `file` was written less than an hour ago.
fn is_fresh(file: &Path) -> bool {
    std::fs::metadata(file)
        .and_then(|m| m.modified())
        .is_ok_and(|t| t.elapsed().is_ok_and(|e| e < HOUR))
}

/// When every repository was cleaned last ([`clean_all`]).
fn all_cleaned(state_dir: &Path) -> PathBuf {
    state_dir.join("turns").join("cleaned")
}

/// Whether it is time for [`clean_all`]: something is kept, and the last time
/// is an hour ago.
pub fn is_cleaning_due(state_dir: &Path) -> bool {
    let stamp = all_cleaned(state_dir);
    stamp.parent().is_some_and(Path::is_dir) && !is_fresh(&stamp)
}

/// Cleans every repository that TermOS keeps something of, also those where
/// no agent works any more. A repository at most once an hour.
pub fn clean_all(state_dir: &Path, keep: &Keep) {
    let stamp = all_cleaned(state_dir);
    let Some(all) = stamp.parent().and_then(|d| std::fs::read_dir(d).ok()) else {
        return;
    };
    // First: who else asks need not begin.
    let _ = std::fs::write(&stamp, "");
    for dir in all.flatten().map(|e| e.path()).filter(|p| p.is_dir()) {
        let done = match checkout_of(state_dir, &dir) {
            Some(turns) => turns.clean(keep),
            None => forget_lost(&dir, keep),
        };
        if let Err(e) = done {
            tracing::warn!("{}: not cleaned: {e}", dir.display());
        }
    }
}

/// A checkout whose turns are in `dir`, through which git reads the rest.
fn checkout_of(state_dir: &Path, dir: &Path) -> Option<Turns> {
    let mut tops: BTreeSet<PathBuf> = BTreeSet::new();
    if let Some(git) = whose(dir) {
        // The main one, by the usual place of its git folder.
        tops.extend(git.parent().map(Path::to_owned));
    }
    tops.extend(Shots::checkouts_in(dir));
    tops.into_iter()
        .filter_map(|t| Turns::open(state_dir, &Own::find(&t).ok()?).ok())
        .find(|t| t.shots.dir() == dir)
}

/// The git folder that the snapshots in `dir` are of.
fn whose(dir: &Path) -> Option<PathBuf> {
    let name = std::fs::read(dir.join(WHOSE)).ok()?;
    Some(crate::worktrees::file_name(&name)).filter(|g| g.is_absolute())
}

/// No checkout of a repository is there any more. A disk can come back: what
/// was kept of it goes when it is too old.
fn forget_lost(dir: &Path, keep: &Keep) -> Result<()> {
    let written = |p: PathBuf| millis(std::fs::metadata(p).and_then(|m| m.modified()));
    let last = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| written(e.path()))
        .max();
    if last.is_some_and(|t| t >= keep.oldest()) {
        return Ok(());
    }
    if let Some(git) = whose(dir) {
        // Through no link: that would be another repository's.
        let ours = git.join("termos");
        if !ours.is_symlink() {
            let objects = ours.join("objects");
            gone(std::fs::remove_dir_all(&objects)).map_err(io_err(&objects))?;
            let _ = std::fs::remove_dir(&ours);
        }
    }
    gone(std::fs::remove_dir_all(dir)).map_err(io_err(dir))
}

impl Keep {
    /// What is from before this goes (Unix milliseconds).
    fn oldest(&self) -> i64 {
        now() - i64::from(self.days) * DAY
    }
}

impl Turns {
    /// Forgets old turns, and then the contents nobody needs any more. At
    /// most once an hour.
    pub fn clean(&self, keep: &Keep) -> Result<()> {
        if !self.shots.dir().is_dir() {
            return Ok(());
        }
        let stamp = self.shots.dir().join("cleaned");
        if is_fresh(&stamp) {
            return Ok(());
        }
        let held = self.shots.lock(None)?;
        std::fs::write(&stamp, "").map_err(io_err(&stamp))?;
        if self.clean_now(&held, keep, HOUR)? {
            // Nor is there anything the next snapshot could begin with.
            return self.shots.forget(held);
        }
        Ok(())
    }

    /// Whether nothing is left that anybody needs: no turn, and no snapshot
    /// for as long as turns are kept.
    fn clean_now(&self, held: &Held, keep: &Keep, age: Duration) -> Result<bool> {
        let oldest = keep.oldest();
        // What a TermOS that was ended was writing.
        let ours = std::fs::read_dir(self.shots.dir());
        for file in ours.into_iter().flatten().flatten().map(|e| e.path()) {
            if file.extension().is_some_and(|e| e == "tmp") {
                gone(std::fs::remove_file(&file)).map_err(io_err(&file))?;
            }
        }
        let (all, others) = self.all();
        let mut unknown = false;
        for file in others {
            // Half of a record, or an old one.
            let time = std::fs::metadata(&file).and_then(|m| m.modified());
            if file.extension().is_some_and(|e| e == "tmp") || millis(time) < oldest {
                gone(std::fs::remove_file(&file)).map_err(io_err(&file))?;
            } else {
                unknown = true;
            }
        }
        let mut count: HashMap<PathBuf, usize> = HashMap::new();
        let mut kept = Vec::new();
        for t in all {
            let n = count.entry(t.top.clone()).or_default();
            *n += 1;
            let open = t.closed == Closed::Open;
            if t.before.at < oldest || (*n > keep.turns && !open) {
                self.drop_turn(&t.id)?;
                continue;
            }
            if !open && !t.trimmed && t.more == 0 && t.before.at < now() - DAY {
                // Its conversation hardly goes on after that.
                let mut t = t.clone();
                t.trim();
                self.save(&t)?;
            }
            kept.push(t);
        }
        if unknown {
            // A later version wrote it, perhaps: what it needs is not known.
            return Ok(false);
        }
        if kept.is_empty() && self.shots.last_used() < oldest {
            return Ok(true);
        }
        loop {
            let named = kept.iter().flat_map(Turn::names).cloned().collect();
            if self.shots.sweep(held, &named, age)? <= keep.bytes {
                return Ok(false);
            }
            // The oldest quarter goes, then once more.
            let closed: Vec<String> = kept
                .iter()
                .filter(|t| t.closed != Closed::Open)
                .map(|t| t.id.clone())
                .collect();
            if closed.is_empty() {
                return Ok(false);
            }
            let stay = closed.len() - closed.len().div_ceil(4);
            for id in &closed[stay..] {
                self.drop_turn(id)?;
                kept.retain(|t| t.id != *id);
            }
        }
    }

    /// Removes everything TermOS kept of this repository's files, in all its
    /// checkouts.
    pub fn forget_all(&self) -> Result<()> {
        let held = self.shots.lock(None)?;
        self.shots.forget(held)
    }
}

/// Every parser of what is not TermOS's own, for the fuzzer.
#[doc(hidden)]
pub fn fuzz(bytes: &[u8]) {
    let text = String::from_utf8_lossy(bytes);
    crate::snapshots::fuzz(bytes);
    if let Some(t) = read_turn(bytes) {
        let body = serde_json::to_vec(&t).expect("it was one");
        assert_eq!(read_turn(&body), Some(t));
    }
    // A name TermOS writes to is in the checkout, and not git's.
    if safe(&text) {
        let path = Path::new(text.as_ref());
        assert!(path.components().all(|c| match c {
            std::path::Component::Normal(n) => !n.eq_ignore_ascii_case(".git"),
            _ => false,
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::changes::tests::{repo, run as git, write};
    use crate::snapshots::loose;
    use std::time::SystemTime;

    fn turns(own: &Own) -> Turns {
        let state = own.path().with_file_name("state");
        Turns::open(&state, own).expect("opened")
    }

    fn agent(own: &Own, who: &str, conversation: &str) -> Who {
        Who {
            who: who.into(),
            conversation: Some(conversation.into()),
            folder: own.path().to_owned(),
            ..Who::default()
        }
    }

    fn l() -> Limits {
        Limits::default()
    }

    fn mkdir(top: &Path, name: &str) {
        std::fs::create_dir_all(top.join(name)).expect("mkdir");
    }

    fn rm(top: &Path, name: &str) {
        let p = top.join(name);
        if p.is_dir() && !p.is_symlink() {
            std::fs::remove_dir_all(p).expect("remove");
        } else {
            std::fs::remove_file(p).expect("remove");
        }
    }

    /// What is in a checkout: each file with its content, each link with
    /// where it leads, each folder that is empty.
    fn disk(top: &Path) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        let mut todo = vec![String::new()];
        while let Some(d) = todo.pop() {
            let mut empty = true;
            for e in std::fs::read_dir(top.join(&d)).expect("list").flatten() {
                empty = false;
                let name = e.file_name().to_string_lossy().into_owned();
                if name == ".git" {
                    continue;
                }
                let path = if d.is_empty() {
                    name
                } else {
                    format!("{d}/{name}")
                };
                let t = e.file_type().expect("type");
                if t.is_dir() {
                    todo.push(path);
                } else if t.is_symlink() {
                    let to = std::fs::read_link(e.path()).expect("link");
                    out.insert(path, format!("-> {}", to.display()));
                } else {
                    let mut bytes = std::fs::read(e.path()).unwrap_or_default();
                    if path.len() == 1 && bytes.len() > 1000 {
                        // The proptest's large ones: only their beginning says something.
                        bytes.truncate(1);
                    }
                    out.insert(path, String::from_utf8_lossy(&bytes).into_owned());
                }
            }
            if empty {
                out.insert(d + "/", String::new());
            }
        }
        out
    }

    /// A turn in which `work` is done.
    fn turn(t: &Turns, own: &Own, work: impl FnOnce(&Path)) -> Turn {
        t.begin(&agent(own, "claude", "c1"), &l())
            .expect("begun")
            .expect("a new one");
        work(own.path());
        t.end(Some("c1"), &l())
            .expect("ended")
            .expect("changed something")
    }

    /// Long enough for the times of files to differ.
    fn a_moment() {
        std::thread::sleep(Duration::from_millis(3 * TICK.unsigned_abs()));
    }

    fn undo(t: &Turns, of: &Turn) -> Undone {
        let plan = t.plan(of, None).expect("a plan");
        t.undo(&plan, &BTreeSet::new()).expect("undone")
    }

    fn acts(p: &Plan) -> Vec<(&str, &Act)> {
        p.steps.iter().map(|s| (s.path.as_str(), &s.act)).collect()
    }

    #[test]
    fn everything_an_agent_did_is_taken_back_and_done_again() {
        let (_dir, own) = repo();
        let top = own.path();
        write(top, "notes.md", "never committed\n");
        mkdir(top, "new/empty");
        write(top, "new/kept.txt", "k\n");
        let t = turns(&own);
        let before = disk(top);
        let done = turn(&t, &own, |top| {
            rm(top, "src");
            rm(top, "notes.md");
            write(top, "a.txt", "one\n2\nthree\n");
            write(top, "new/more.txt", "m\n");
            mkdir(top, "made/deep");
            write(top, "made/deep/x", "x\n");
        });
        let after = disk(top);
        let files: Vec<_> = done
            .files
            .iter()
            .map(|f| (f.path.as_str(), f.added, f.removed))
            .collect();
        assert_eq!(
            files,
            [
                ("a.txt", Some(1), Some(1)),
                ("made/deep/x", Some(1), Some(0)),
                ("new/more.txt", Some(1), Some(0)),
                ("notes.md", Some(0), Some(1)),
                ("src/old.rs", Some(0), Some(6)),
            ]
        );
        let index = std::fs::read(top.join(".git/index")).expect("index");
        let back = undo(&t, &done);
        assert_eq!(disk(top), before);
        assert!(back.kept.is_empty());
        assert_eq!(back.done.len(), 5);
        assert_eq!(back.turn.undoes.as_ref(), Some(&done.id));
        assert_eq!(
            (back.turn.files[0].added, back.turn.files[0].removed),
            (Some(1), Some(1))
        );
        // Nothing is staged, nor anything of git's changed.
        assert_eq!(std::fs::read(top.join(".git/index")).expect("index"), index);
        // Once more does nothing, and is not kept.
        let n = t.list().len();
        let nothing = undo(&t, &done);
        assert!(nothing.done.is_empty() && nothing.kept.is_empty());
        assert_eq!(t.list().len(), n);
        // The undo is undone, and that again.
        let forth = undo(&t, &back.turn);
        assert_eq!(disk(top), after);
        undo(&t, &forth.turn);
        assert_eq!(disk(top), before);
        assert_eq!(t.list().len(), 4);
        assert_eq!(t.list()[3], done);
    }

    #[test]
    fn one_file_of_a_turn() {
        let (_dir, own) = repo();
        let top = own.path();
        let t = turns(&own);
        let done = turn(&t, &own, |top| {
            write(top, "a.txt", "x\n");
            std::fs::rename(top.join("src/old.rs"), top.join("src/new.rs")).expect("rename");
        });
        let new = done.files.iter().find(|f| f.path == "src/new.rs");
        assert_eq!(new.expect("listed").old_path.as_deref(), Some("src/old.rs"));
        // One that was only renamed gets its name back.
        let plan = t.plan(&done, Some(&["src/new.rs".into()])).expect("a plan");
        t.undo(&plan, &BTreeSet::new()).expect("undone");
        let now = disk(top);
        assert_eq!(now["a.txt"], "x\n");
        assert!(now.contains_key("src/old.rs") && !now.contains_key("src/new.rs"));
    }

    /// What was there before the turn is not the turn's, also when only the
    /// turn made git see it.
    #[test]
    fn what_was_ignored_before_is_never_deleted() {
        let (dir, own) = repo();
        let top = own.path();
        let list = dir.path().join("ignore");
        std::fs::write(&list, "*.mine\n").expect("write");
        git(
            top,
            &["config", "core.excludesFile", &list.display().to_string()],
        );
        write(top, ".gitignore", "node_modules/\n");
        write(top, ".git/info/exclude", "*.log\n");
        for (d, f) in [
            ("node_modules/a", "x.js"),
            (".venv/lib", "y.py"),
            ("own", "z.mine"),
        ] {
            mkdir(top, d);
            write(top, &format!("{d}/{f}"), "the user's\n");
        }
        write(top, ".venv/.gitignore", "*\n");
        write(top, "own/code.rs", "code\n");
        write(top, "own/old.log", "log\n");
        a_moment();
        let t = turns(&own);
        let done = turn(&t, &own, |top| {
            write(top, ".gitignore", "");
            write(top, ".git/info/exclude", "");
            std::fs::write(&list, "").expect("write");
            rm(top, ".venv/.gitignore");
            write(top, "own/made.rs", "made\n");
        });
        // They only came into the snapshot: the turn did not touch them.
        let named: Vec<_> = done.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(named, [".gitignore", "own/made.rs"]);
        // Also when a record says so, they stay.
        let mut done = done;
        let after = t.shots.files(&done.after.as_ref().expect("ended").tree);
        let after = after.expect("files");
        for path in [
            ".venv/lib/y.py",
            "node_modules/a/x.js",
            "own/old.log",
            "own/z.mine",
        ] {
            done.files.push(TurnFile {
                path: path.into(),
                after: after.get(path).cloned(),
                ..TurnFile::default()
            });
        }
        let plan = t.plan(&done, None).expect("a plan");
        let kept: Vec<_> = plan.kept().collect();
        assert_eq!(
            kept,
            [
                (".venv/lib/y.py", &Reason::WasThere),
                ("node_modules/a/x.js", &Reason::WasThere),
                ("own/old.log", &Reason::WasThere),
                ("own/z.mine", &Reason::WasThere),
            ]
        );
        // Nor when somebody insists.
        let all = plan.steps.iter().map(|s| s.path.clone()).collect();
        t.undo(&plan, &all).expect("undone");
        let now = disk(top);
        for f in [
            "node_modules/a/x.js",
            ".venv/lib/y.py",
            "own/z.mine",
            "own/old.log",
        ] {
            assert!(now.contains_key(f), "{f}");
        }
        assert_eq!(now[".gitignore"], "node_modules/\n");
        assert!(!now.contains_key("own/made.rs"));
        // More than TermOS remembers: then nothing is deleted.
        let mut cut = done.clone();
        (cut.ignored, cut.ignored_cut) = (Vec::new(), true);
        write(top, "own/made.rs", "made\n");
        let plan = t.plan(&cut, Some(&["own/made.rs".into()])).expect("a plan");
        assert_eq!(acts(&plan), [("own/made.rs", &Act::Keep(Reason::WasThere))]);
    }

    /// Old files that nobody looked at, and the turn staged them.
    #[test]
    fn untracked_files_nobody_looks_at_are_not_deleted() {
        let (_dir, own) = repo();
        let top = own.path();
        git(top, &["config", "status.showUntrackedFiles", "no"]);
        write(top, "diary", "old\n");
        write(top, "list", "old\n");
        a_moment();
        let t = turns(&own);
        let done = turn(&t, &own, |top| {
            write(top, "list", "new\n");
            git(top, &["add", "diary", "list"]);
        });
        // The other one is as it was.
        assert_eq!(done.files.len(), 1);
        let back = undo(&t, &done);
        assert_eq!(back.kept, [("list".into(), Reason::WasThere)]);
        assert!(top.join("diary").exists() && top.join("list").exists());
    }

    #[test]
    fn what_was_too_large_before_is_not_deleted_either() {
        let (_dir, own) = repo();
        let top = own.path();
        let large = "x".repeat(9 * 1024 * 1024);
        write(top, "large.csv", &large);
        write(top, "grows.csv", "a\n");
        write(top, "stays.csv", "a\n");
        let t = turns(&own);
        let done = turn(&t, &own, |top| {
            write(top, "large.csv", "short now\n");
            write(top, "grows.csv", &large);
            write(top, "stays.csv", "b\n");
        });
        let grown = done
            .files
            .iter()
            .find(|f| f.path == "grows.csv")
            .expect("listed");
        assert!(grown.after.is_none() && grown.there);
        // TermOS has no copy of the large one: replacing it would lose it.
        let all = ["large.csv", "grows.csv", "stays.csv"].map(String::from);
        let plan = t.plan(&done, None).expect("a plan");
        let back = t.undo(&plan, &all.into()).expect("undone");
        assert_eq!(back.done, ["stays.csv"]);
        assert_eq!(
            back.kept,
            [
                ("grows.csv".into(), Reason::NotKept),
                ("large.csv".into(), Reason::WasThere),
            ]
        );
        assert_eq!(disk(top)["grows.csv"].len(), large.len());
        assert_eq!(disk(top)["large.csv"], "short now\n");
    }

    /// The turn deletes a file and has git ignore it; then the user writes
    /// a new one. No snapshot has that.
    #[test]
    fn a_new_file_that_is_ignored_is_not_replaced() {
        let (_dir, own) = repo();
        let top = own.path();
        let t = turns(&own);
        let done = turn(&t, &own, |top| {
            rm(top, "a.txt");
            git(top, &["rm", "-q", "--cached", "a.txt"]);
            write(top, ".gitignore", "a.txt\n");
        });
        write(top, "a.txt", "written since\n");
        let plan = t.plan(&done, Some(&["a.txt".into()])).expect("a plan");
        assert_eq!(acts(&plan), [("a.txt", &Act::Keep(Reason::NotKept))]);
        t.undo(&plan, &["a.txt".into()].into()).expect("nothing");
        assert_eq!(disk(top)["a.txt"], "written since\n");
        // Not either when it comes after the question.
        rm(top, "a.txt");
        let plan = t.plan(&done, None).expect("a plan");
        assert_eq!(acts(&plan)[1], ("a.txt", &Act::Write));
        write(top, "a.txt", "written just now\n");
        let back = t.undo(&plan, &BTreeSet::new()).expect("undone");
        assert_eq!(back.kept, [("a.txt".into(), Reason::NotKept)]);
        assert_eq!(disk(top)["a.txt"], "written just now\n");
    }

    #[test]
    fn what_was_changed_since_stays_or_loses_only_the_turns_lines() {
        let (_dir, own) = repo();
        let top = own.path();
        let lines = |of: &[&str]| of.join("\n") + "\n";
        let old = ["1", "2", "3", "4", "5", "6", "7", "8", "9"];
        for f in ["both", "same", "reverted", "bin"] {
            write(top, f, &lines(&old));
        }
        std::fs::write(top.join("bin"), b"\0\x01").expect("write");
        let t = turns(&own);
        let done = turn(&t, &own, |top| {
            for f in ["both", "same", "reverted"] {
                write(
                    top,
                    f,
                    &lines(&["1", "two", "3", "4", "5", "6", "7", "8", "9"]),
                );
            }
            std::fs::write(top.join("bin"), b"\0\x02").expect("write");
            write(top, "made", "made\n");
        });
        // The user's: another line, the same line, the turn's taken back.
        write(
            top,
            "both",
            &lines(&["1", "two", "3", "4", "5", "6", "7", "eight", "9"]),
        );
        write(
            top,
            "same",
            &lines(&["1", "2nd", "3", "4", "5", "6", "7", "8", "9"]),
        );
        write(
            top,
            "reverted",
            &lines(&["1", "2", "3", "4", "5", "6", "7", "eight", "9"]),
        );
        std::fs::write(top.join("bin"), b"\0\x03").expect("write");
        write(top, "made", "made, and edited\n");
        let plan = t.plan(&done, None).expect("a plan");
        let how: Vec<_> = acts(&plan);
        assert_eq!(how[0], ("bin", &Act::Keep(Reason::Changed)));
        assert!(matches!(how[1], ("both", Act::Merge(_))), "{how:?}");
        assert_eq!(how[2], ("made", &Act::Keep(Reason::Changed)));
        assert_eq!(how[3], ("reverted", &Act::Already));
        assert_eq!(how[4], ("same", &Act::Keep(Reason::Changed)));
        // What a file has in it is not in a message by accident.
        assert!(!format!("{plan:?}").contains("eight"));
        let was = disk(top);
        let back = t
            .undo(&plan, &["same".into(), "made".into()].into())
            .expect("undone");
        assert_eq!(back.kept, [("bin".into(), Reason::Changed)]);
        let now = disk(top);
        assert_eq!(
            now["both"],
            lines(&["1", "2", "3", "4", "5", "6", "7", "eight", "9"])
        );
        assert_eq!(now["same"], lines(&old));
        assert!(!now.contains_key("made"));
        assert_eq!(now["reverted"], was["reverted"]);
        // And what was there is kept.
        undo(&t, &back.turn);
        assert_eq!(disk(top), was);
    }

    #[test]
    fn a_file_changed_after_the_question_stays() {
        let (_dir, own) = repo();
        let top = own.path();
        let t = turns(&own);
        let done = turn(&t, &own, |top| {
            write(top, "a.txt", "agent\n");
            write(top, "b.txt", "agent\n");
            write(top, "c.txt", "agent\n");
        });
        let plan = t.plan(&done, None).expect("a plan");
        // The same size, so only the content tells.
        write(top, "a.txt", "user!\n");
        write(top, "b.txt", "user!\n");
        let back = t.undo(&plan, &["a.txt".into()].into()).expect("undone");
        assert_eq!(back.done, ["c.txt"]);
        assert_eq!(
            back.kept,
            [
                ("a.txt".into(), Reason::Moved),
                ("b.txt".into(), Reason::Moved)
            ]
        );
        assert_eq!(disk(top)["a.txt"], "user!\n");
        assert_eq!(disk(top)["b.txt"], "user!\n");
        // Between the check and the change, too.
        let p = |t: &Turns, name: &str| match Place::reach(t.top(), name, None) {
            Ok(Way::To(p)) => p,
            other => panic!("{other:?}"),
        };
        let was = p(&t, "a.txt").find().expect("found");
        write(top, "a.txt", "third\n");
        assert_eq!(t.remove("a.txt", &was), Err(Reason::Moved));
        let from = top.with_file_name("from");
        std::fs::write(&from, "x").expect("write");
        let body = Body::File(&from, Mode::New(false));
        assert!(!p(&t, "a.txt").put(body, &was).expect("looked"));
        assert!(!p(&t, "a.txt").put(body, &Found::Nothing).expect("looked"));
        assert_eq!(disk(top)["a.txt"], "third\n");
        assert_eq!(disk(top).len(), 3, "nothing is left lying about");
    }

    #[cfg(unix)]
    #[test]
    fn links_lead_nowhere() {
        let (dir, own) = repo();
        let top = own.path();
        let out = dir.path().join("out");
        std::fs::create_dir(&out).expect("mkdir");
        std::fs::write(out.join("old.rs"), "elsewhere\n").expect("write");
        std::os::unix::fs::symlink("a.txt", top.join("link")).expect("link");
        let t = turns(&own);
        // The turn puts a link where a folder was, and where a file was.
        let done = turn(&t, &own, |top| {
            rm(top, "src");
            std::os::unix::fs::symlink(&out, top.join("src")).expect("link");
            rm(top, "a.txt");
            std::os::unix::fs::symlink(out.join("old.rs"), top.join("a.txt")).expect("link");
            rm(top, "link");
        });
        let before = disk(top);
        let back = undo(&t, &done);
        assert!(back.kept.is_empty(), "{:?}", back.kept);
        let now = disk(top);
        assert_eq!(now["a.txt"], "one\ntwo\nthree\n");
        assert_eq!(now["link"], "-> a.txt");
        assert!(now.contains_key("src/old.rs"));
        undo(&t, &back.turn);
        assert_eq!(disk(top), before);
        undo(&t, &done);
        // A link that somebody else made: what is behind it stays.
        let done = turn(&t, &own, |top| {
            write(top, "src/old.rs", "changed\n");
            write(top, "src/new.rs", "new\n");
        });
        rm(top, "src");
        std::os::unix::fs::symlink(&out, top.join("src")).expect("link");
        std::fs::write(out.join("new.rs"), "new\n").expect("write");
        let plan = t.plan(&done, None).expect("a plan");
        let all = plan.steps.iter().map(|s| s.path.clone()).collect();
        let back = t.undo(&plan, &all).expect("undone");
        assert!(back.done.is_empty(), "{:?}", back.done);
        let read = |f: &str| std::fs::read_to_string(out.join(f)).expect("there");
        assert_eq!(
            (read("old.rs"), read("new.rs")),
            ("elsewhere\n".into(), "new\n".into())
        );
        // One put there after the question.
        rm(top, "src");
        mkdir(top, "src");
        write(top, "src/old.rs", "changed\n");
        write(top, "src/new.rs", "new\n");
        std::fs::write(out.join("old.rs"), "changed\n").expect("write");
        let plan = t.plan(&done, None).expect("a plan");
        assert_eq!(plan.acts().count(), 2);
        rm(top, "src");
        std::os::unix::fs::symlink(&out, top.join("src")).expect("link");
        let back = t.undo(&plan, &all_of(&plan)).expect("undone");
        assert!(back.done.is_empty());
        assert_eq!(
            (read("old.rs"), read("new.rs")),
            ("changed\n".into(), "new\n".into())
        );
    }

    #[cfg(unix)]
    fn all_of(p: &Plan) -> BTreeSet<String> {
        p.steps.iter().map(|s| s.path.clone()).collect()
    }

    #[test]
    fn a_folder_in_the_way_with_something_in_it_stays_whole() {
        let (_dir, own) = repo();
        let top = own.path();
        write(top, ".gitignore", "*.log\n");
        let t = turns(&own);
        let done = turn(&t, &own, |top| {
            rm(top, "a.txt");
            mkdir(top, "a.txt/in/empty");
            write(top, "a.txt/in/x", "x\n");
            write(top, "a.txt/y", "y\n");
            rm(top, "src");
            write(top, "src", "a file now\n");
        });
        write(top, "a.txt/run.log", "nobody has a copy\n");
        let before = disk(top);
        let back = undo(&t, &done);
        let why = |f: &str| Reason::InTheWay(f.into());
        assert_eq!(
            back.kept,
            [
                ("a.txt".into(), why("a.txt/run.log")),
                ("a.txt/in/x".into(), why("a.txt")),
                ("a.txt/y".into(), why("a.txt")),
            ]
        );
        let mut now = disk(top);
        assert!(now.remove("src/old.rs").is_some());
        now.insert("src".into(), "a file now\n".into());
        assert_eq!(now, before);
        // Without it, there is room.
        rm(top, "a.txt/run.log");
        assert!(undo(&t, &done).kept.is_empty());
        assert_eq!(disk(top)["a.txt"], "one\ntwo\nthree\n");
        // A file in the way of a folder, which the user changed.
        let done = turn(&t, &own, |top| {
            rm(top, "src");
            write(top, "src", "a file now\n");
        });
        write(top, "src", "and edited\n");
        let back = undo(&t, &done);
        assert_eq!(
            back.kept,
            [
                ("src".into(), Reason::Changed),
                ("src/old.rs".into(), why("src"))
            ]
        );
        assert_eq!(disk(top)["src"], "and edited\n");
    }

    #[test]
    fn names_that_lead_out_of_the_checkout_are_refused() {
        for bad in [
            "",
            "/etc/x",
            "../x",
            "a/../../x",
            "a//b",
            "./a",
            "a/.",
            ".git/hooks/x",
            "a/.GIT/x",
            ".git",
            "git~1/x",
            ".git./x",
            ".git /x",
            ".g\u{200c}it/x",
            "a\0b",
            "a\u{fffd}",
        ] {
            assert!(!safe(bad), "{bad:?}");
        }
        for good in [
            "a",
            "a/b.txt",
            ".github/x",
            ".gitignore",
            "a..b",
            "..a",
            "git~2",
        ] {
            assert!(safe(good), "{good:?}");
        }
        for bad in [
            "C:x", "a\\b", "nul", "Aux.txt", "com1", "LPT9.log", "a.", "a ",
        ] {
            assert!(!windows_name(bad), "{bad:?}");
        }
        for good in ["common", "nul0x", "a.b", "com", "console.log"] {
            assert!(windows_name(good), "{good:?}");
        }
        let (dir, own) = repo();
        let top = own.path();
        let t = turns(&own);
        let mut done = turn(&t, &own, |top| write(top, "a.txt", "x\n"));
        let of = done.files[0].clone();
        for path in ["../x", ".git/hooks/post-commit", "/x"] {
            done.files.push(TurnFile {
                path: path.into(),
                after: None,
                ..of.clone()
            });
        }
        let mut plan = t.plan(&done, None).expect("a plan");
        assert_eq!(plan.kept().filter(|k| *k.1 == Reason::Name).count(), 3);
        // Nor when the plan itself says so.
        for s in &mut plan.steps {
            s.act = Act::Write;
        }
        let back = t.undo(&plan, &BTreeSet::new()).expect("undone");
        assert_eq!(back.done, ["a.txt"]);
        assert!(!dir.path().join("x").exists());
        assert!(!top.join(".git/hooks/post-commit").exists());
    }

    /// Whoever can write into `.git` can put something else under an id;
    /// and the user can throw away what only their history had.
    #[test]
    fn an_earlier_version_that_is_gone_or_forged_is_not_written() {
        let (_dir, own) = repo();
        let top = own.path();
        write(top, "forged", "good\n");
        write(top, "gone", "good too\n");
        let t = turns(&own);
        let done = turn(&t, &own, |top| {
            write(top, "forged", "evil\n");
            write(top, "gone", "later\n");
            write(top, "a.txt", "x\n");
        });
        let id = |p: &str, before: bool| {
            let f = done.files.iter().find(|f| f.path == p).expect("listed");
            let e = if before { &f.before } else { &f.after };
            e.clone().expect("an entry").id
        };
        let at = |id: String| loose(&t.shots.objects(), &id);
        std::fs::remove_file(at(id("forged", true))).expect("remove");
        std::fs::copy(at(id("forged", false)), at(id("forged", true))).expect("copy");
        std::fs::remove_file(at(id("gone", true))).expect("remove");
        let plan = t.plan(&done, None).expect("a plan");
        assert_eq!(acts(&plan)[2], ("gone", &Act::Keep(Reason::Lost)));
        let back = t.undo(&plan, &BTreeSet::new()).expect("undone");
        assert_eq!(back.done, ["a.txt"]);
        assert_eq!(back.kept.len(), 2);
        assert_eq!(disk(top)["forged"], "evil\n");
        assert_eq!(disk(top)["gone"], "later\n");
    }

    /// The agent commits, and the user takes that commit out of the history.
    #[test]
    fn commits_and_branches_in_a_turn() {
        let (_dir, own) = repo();
        let top = own.path();
        write(top, "b.txt", "b\n");
        git(top, &["add", "-A"]);
        git(top, &["commit", "-q", "-m", "second"]);
        let t = turns(&own);
        let before = disk(top);
        let done = turn(&t, &own, |top| {
            write(top, "a.txt", "committed\n");
            rm(top, "b.txt");
            git(top, &["checkout", "-q", "-b", "other"]);
            git(top, &["add", "-A"]);
            git(top, &["commit", "-q", "-m", "the agent's"]);
        });
        let after = done.after.clone().expect("ended");
        assert_eq!(
            (done.before.branch.as_str(), after.branch.as_str()),
            ("main", "other")
        );
        assert_ne!(done.before.head, after.head);
        let work = disk(top);
        // The history of both goes.
        git(top, &["checkout", "-q", "--orphan", "fresh"]);
        git(top, &["commit", "-q", "-m", "fresh"]);
        git(top, &["branch", "-q", "-D", "other", "main"]);
        git(top, &["reflog", "expire", "--expire=now", "--all"]);
        git(top, &["gc", "-q", "--prune=now"]);
        let back = undo(&t, &done);
        assert!(back.kept.is_empty(), "{:?}", back.kept);
        assert_eq!(disk(top), before);
        // What the undo replaced was only in a commit, which goes as well.
        git(top, &["rm", "-q", "-r", "--cached", "."]);
        git(
            top,
            &["commit", "-q", "--amend", "--allow-empty", "-m", "nothing"],
        );
        git(top, &["reflog", "expire", "--expire=now", "--all"]);
        git(top, &["gc", "-q", "--prune=now"]);
        undo(&t, &back.turn);
        assert_eq!(disk(top), work);
    }

    /// What is there now was only in a commit, and that is gone by the time
    /// the user says yes: nobody has a copy.
    #[test]
    fn what_nobody_has_any_more_is_not_replaced() {
        let (_dir, own) = repo();
        let top = own.path();
        let t = turns(&own);
        let done = turn(&t, &own, |top| write(top, "a.txt", "agent\n"));
        write(top, "a.txt", "the user's\n");
        git(top, &["commit", "-q", "-a", "-m", "mine"]);
        let plan = t.plan(&done, None).expect("a plan");
        git(top, &["reset", "-q", "--soft", "HEAD^"]);
        git(top, &["reset", "-q"]);
        git(top, &["reflog", "expire", "--expire=now", "--all"]);
        git(top, &["gc", "-q", "--prune=now"]);
        let anyway = BTreeSet::from(["a.txt".to_owned()]);
        let back = t.undo(&plan, &anyway).expect("nothing");
        assert_eq!(back.kept, [("a.txt".into(), Reason::NotKept)]);
        assert_eq!(disk(top)["a.txt"], "the user's\n");
        // With a new plan there is a copy.
        let plan = t.plan(&done, None).expect("a plan");
        let back = t.undo(&plan, &anyway).expect("undone");
        assert_eq!(disk(top)["a.txt"], "one\ntwo\nthree\n");
        undo(&t, &back.turn);
        assert_eq!(disk(top)["a.txt"], "the user's\n");
    }

    #[test]
    fn turns_begin_and_end() {
        let (_dir, own) = repo();
        let top = own.path();
        let t = turns(&own);
        assert!(t.list().is_empty());
        assert!(
            !top.with_file_name("state").exists(),
            "looking writes nothing"
        );
        // Nothing was changed: there is no turn.
        let claude = agent(&own, "claude", "c1");
        assert!(t.begin(&claude, &l()).expect("begun").is_some());
        assert_eq!(t.list().len(), 1);
        assert_eq!(t.end(Some("c1"), &l()).expect("ended"), None);
        assert!(t.list().is_empty());
        assert_eq!(t.end(Some("c1"), &l()).expect("nothing open"), None);
        // The same prompt twice is one turn.
        let codex = Who {
            turn: Some("t7".into()),
            pane: Some(4),
            ..agent(&own, "codex", "x")
        };
        let first = t.begin(&codex, &l()).expect("begun").expect("new");
        write(top, "a.txt", "codex\n");
        assert_eq!(t.begin(&codex, &l()).expect("known"), None);
        // What an open one changed so far.
        let open = &t.list()[0];
        assert_eq!((open.closed, open.files.len()), (Closed::Open, 1));
        assert_eq!(open.after, None);
        let mut g = Glance::new();
        assert_eq!(
            t.since(open, &mut g).expect("known"),
            (open.files.clone(), 0)
        );
        let ids = |f: &TurnFile| [&f.before, &f.after].map(|e| e.clone().map(|e| e.id));
        let [from, to] = ids(&open.files[0]);
        let diff = t.shots().diff(from.as_deref(), to.as_deref(), Some(&g));
        assert!(diff.expect("a diff").iter().any(|l| l.text == "codex"));
        // Another agent beside it: both say so.
        t.begin(&claude, &l()).expect("begun").expect("new");
        write(top, "b.txt", "claude\n");
        let list = t.list();
        assert_eq!(
            (&list[0].beside[..], &list[1].beside[..]),
            (&["codex".into()][..], &["claude".into()][..])
        );
        // Nobody said that codex was done.
        let next = Who {
            turn: Some("t8".into()),
            ..codex.clone()
        };
        t.begin(&next, &l()).expect("begun").expect("new");
        let list = t.list();
        let old = list.iter().find(|x| x.id == first.id).expect("kept");
        assert_eq!((old.closed, old.files.len()), (Closed::NextPrompt, 2));
        // One agent starts another in its own pane, and works on afterwards.
        write(top, "c.txt", "c\n");
        let new = Who {
            pane: Some(4),
            ..agent(&own, "gemini", "g")
        };
        t.begin(&new, &l()).expect("begun").expect("new");
        let open: Vec<(String, Vec<String>)> = t
            .list()
            .into_iter()
            .filter(|t| t.closed == Closed::Open)
            .map(|t| (t.who, t.beside))
            .collect();
        let beside =
            |who: &str, others: [&str; 2]| (who.to_owned(), others.map(String::from).into());
        assert_eq!(
            open,
            [
                beside("gemini", ["codex", "claude"]),
                beside("codex", ["claude", "gemini"]),
                beside("claude", ["codex", "gemini"]),
            ]
        );
        let ended = t.end(Some("c1"), &l()).expect("ended").expect("changed");
        assert_eq!(
            (ended.who.as_str(), ended.closed),
            ("claude", Closed::Ended)
        );
        // A turn already done is not begun again.
        assert_eq!(t.begin(&codex, &l()).expect("known"), None);
    }

    /// Claude Code says that it is done, a hook of the user's sends it back to
    /// work, and it says so once more, without a prompt in between.
    #[test]
    fn work_after_the_end_is_in_the_turn_too() {
        let (_dir, own) = repo();
        let top = own.path();
        write(top, ".gitignore", ".env\n");
        write(top, ".env", "KEY=1\n");
        write(top, "mine", "mine\n");
        a_moment();
        let t = turns(&own);
        let before = disk(top);
        let done = turn(&t, &own, |top| write(top, "a.txt", "x\n"));
        assert_eq!(done.closed, Closed::Ended);
        // Twice is once.
        assert_eq!(t.end(Some("c1"), &l()).expect("nothing"), None);
        assert_eq!(t.list(), std::slice::from_ref(&done));
        rm(top, "mine");
        write(top, ".gitignore", "");
        write(top, "b.txt", "x\n");
        // Somebody else's end has nothing to do with it, nor has the end of
        // the conversation: the user may have written these.
        assert_eq!(t.end(Some("c2"), &l()).expect("nothing"), None);
        assert_eq!(t.end(None, &l()).expect("nothing"), None);
        assert_eq!(t.leave(Some("c1"), &l()).expect("nothing"), None);
        assert_eq!(t.list(), std::slice::from_ref(&done));
        let more = t.end(Some("c1"), &l()).expect("ended").expect("more");
        assert_eq!((&more.id, more.closed), (&done.id, Closed::NextPrompt));
        let named: Vec<_> = more.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(named, [".gitignore", "a.txt", "b.txt", "mine"]);
        assert_eq!(t.list(), std::slice::from_ref(&more));
        // What was ignored then is not the turn's, late as it is.
        let back = undo(&t, &more);
        assert!(back.kept.is_empty(), "{:?}", back.kept);
        assert_eq!(disk(top), before);
        // Undone, and the agent has nothing more to say.
        assert_eq!(t.end(Some("c1"), &l()).expect("nothing"), None);
        assert_eq!(t.list().len(), 2);
        // It works on after the undo: that is a part of it as well.
        write(top, "c.txt", "x\n");
        let more = t.end(Some("c1"), &l()).expect("ended").expect("more");
        assert_eq!(
            (more.files.len(), &more.beside[..]),
            (1, &["undo".into()][..])
        );
        // A day later it is not known any more what else was there.
        let mut old = more;
        old.trim();
        t.save(&old).expect("saved");
        write(top, "d.txt", "x\n");
        let more = t.end(Some("c1"), &l()).expect("ended").expect("more");
        let plan = t.plan(&more, None).expect("a plan");
        assert_eq!(plan.acts().count(), 0, "{plan:?}");
    }

    /// It changed nothing before a hook of the user's sent it back to work:
    /// what it does then is not a part of the turn before.
    #[test]
    fn work_after_an_empty_turn_is_a_turn_of_its_own() {
        let (_dir, own) = repo();
        let t = turns(&own);
        let first = turn(&t, &own, |top| write(top, "a.txt", "x\n"));
        write(own.path(), "a.txt", "the user's\n");
        let claude = agent(&own, "claude", "c1");
        t.begin(&claude, &l()).expect("begun").expect("new");
        assert_eq!(t.end(Some("c1"), &l()).expect("ended"), None);
        assert_eq!(t.list().len(), 1, "it is not shown");
        assert_eq!(t.last().map(|t| t.id), Some(first.id.clone()));
        write(own.path(), "b.txt", "x\n");
        let done = t.end(Some("c1"), &l()).expect("ended").expect("more");
        assert_ne!(done.id, first.id);
        let named: Vec<_> = done.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(named, ["b.txt"]);
        // Nothing is left of an empty one when the next begins.
        for _ in 0..3 {
            t.begin(&claude, &l()).expect("begun").expect("new");
            assert_eq!(t.end(Some("c1"), &l()).expect("ended"), None);
        }
        assert_eq!(t.all().0.len(), 3);
        // The next prompt could not be kept: that is said, and what came
        // after it is in no turn.
        let none = Limits {
            time: Some(Duration::ZERO),
            ..l()
        };
        t.begin(&claude, &none).expect_err("no time");
        write(own.path(), "c.txt", "x\n");
        assert_eq!(t.end(Some("c1"), &l()).expect("nothing"), None);
        assert!(t.failed(7).is_some());
        assert_eq!(t.list()[0].files.len(), 1);
    }

    /// Who worked in between is named.
    #[test]
    fn work_after_the_end_names_who_else_worked() {
        let (_dir, own) = repo();
        let t = turns(&own);
        turn(&t, &own, |top| write(top, "a.txt", "x\n"));
        t.begin(&agent(&own, "codex", "x"), &l()).expect("begun");
        write(own.path(), "b.txt", "codex\n");
        t.end(Some("x"), &l()).expect("ended").expect("changed");
        t.end(Some("c1"), &l()).expect("ended").expect("more");
        let beside: Vec<_> = t.list().into_iter().map(|t| (t.who, t.beside)).collect();
        assert_eq!(
            beside,
            [
                ("codex".to_owned(), vec!["claude".to_owned()]),
                ("claude".to_owned(), vec!["codex".to_owned()]),
            ]
        );
    }

    /// A command in the background ends and wakes the agent.
    #[test]
    fn an_agent_that_goes_on_by_itself_has_a_turn() {
        let (_dir, own) = repo();
        let t = turns(&own);
        let claude = agent(&own, "claude", "c1");
        t.begin(&claude, &l()).expect("begun").expect("new");
        write(own.path(), "a.txt", "x\n");
        // In the middle of its work it is that turn's.
        assert_eq!(t.go_on(&claude, &l()).expect("known"), None);
        t.end(Some("c1"), &l()).expect("ended").expect("changed");
        write(own.path(), "a.txt", "the user's\n");
        t.go_on(&claude, &l()).expect("begun").expect("new");
        write(own.path(), "b.txt", "x\n");
        let done = t.end(Some("c1"), &l()).expect("ended").expect("changed");
        assert_eq!((done.files.len(), done.closed), (1, Closed::Ended));
        assert_eq!(t.list().len(), 2);
    }

    /// Says of the server `s` that it was started at `started`, with an agent
    /// in these panes since then.
    fn asked(own: &Own, started: i64, panes: &[(u64, i64)]) -> Turns {
        let panes: BTreeMap<u64, i64> = panes.iter().copied().collect();
        turns(own).asking(Arc::new(move |s| match s {
            "s" => Agents::Run {
                started,
                panes: panes.clone(),
            },
            "gone" => Agents::Gone,
            _ => Agents::Unknown,
        }))
    }

    fn in_pane(own: &Own, who: &str, server: &str, pane: Option<u64>) -> Who {
        Who {
            pane,
            server: Some(server.into()),
            ..agent(own, who, who)
        }
    }

    /// Its window was closed, or it was killed: nobody says that it is done.
    #[test]
    fn a_turn_whose_agent_is_gone_ends() {
        let (_dir, own) = repo();
        let top = own.path();
        let open = |t: &Turns| -> Vec<String> {
            let list = t.list().into_iter();
            list.filter(|t| t.closed == Closed::Open)
                .map(|t| t.who)
                .collect()
        };
        let long_ago = now() - DAY;
        let t = asked(&own, long_ago, &[(3, long_ago), (4, long_ago)]);
        for (who, server, pane) in [
            ("claude", "s", Some(3)),
            ("codex", "s", Some(4)),
            ("termos", "s", None),
            ("other", "elsewhere", Some(3)),
            ("gemini", "gone", Some(3)),
        ] {
            let who = in_pane(&own, who, server, pane);
            t.begin(&who, &l()).expect("begun").expect("new");
            write(top, &who.who, "x\n");
        }
        // The next prompt ends those that are known to be gone.
        assert_eq!(open(&t), ["gemini", "other", "termos", "codex", "claude"]);
        t.begin(&in_pane(&own, "next", "s", Some(4)), &l())
            .expect("begun");
        assert_eq!(open(&t), ["next", "other", "termos", "codex", "claude"]);
        // Claude's pane is gone, and in codex's there is another one by now.
        a_moment();
        let t = asked(&own, long_ago, &[(4, now())]);
        t.end_abandoned().expect("ended");
        assert_eq!(open(&t), ["other", "termos"]);
        let find = |t: &Turns, who: &str| {
            let list = t.list().into_iter();
            list.clone().find(|t| t.who == who).expect("still there")
        };
        assert_eq!(find(&t, "claude").closed, Closed::NextPrompt);
        // What the user does from now on is theirs.
        write(top, "claude", "edited since\n");
        write(top, "a.txt", "edited since\n");
        let plan = t.plan(&find(&t, "claude"), None).expect("a plan");
        assert_eq!(plan.changed_since().collect::<Vec<_>>(), ["claude"]);
        assert!(plan.steps.iter().all(|s| s.path != "a.txt"));
        // TermOS's own agent ends with its server.
        let t = asked(&own, now(), &[]);
        t.end_abandoned().expect("ended");
        assert_eq!(open(&t), ["other"]);
        // Nobody can say anything about this one: a day is long enough.
        let mut other = find(&t, "other");
        other.before.at -= DAY + 1;
        t.save(&other).expect("saved");
        turns(&own).end_abandoned().expect("ended");
        assert!(open(&t).is_empty());
    }

    /// One new file more or less, and a folder of them is in one snapshot and
    /// not in the other: that is nothing the agent did.
    #[test]
    fn files_that_only_fell_out_of_a_snapshot_are_not_the_turns() {
        let named = |t: &Turn| -> Vec<(String, bool)> {
            let files = t.files.iter();
            files.map(|f| (f.path.clone(), f.after.is_some())).collect()
        };
        for before in [990, 1010] {
            let (_dir, own) = repo();
            let top = own.path();
            mkdir(top, "gen");
            for i in 0..before {
                write(top, &format!("gen/{i}"), "x\n");
            }
            a_moment();
            let t = turns(&own);
            let t = &t;
            let claude = agent(&own, "claude", "c1");
            t.begin(&claude, &l()).expect("begun").expect("new");
            write(top, "a.txt", "x\n");
            // Written once more as it was, changed, and removed.
            write(top, "gen/1", "x\n");
            write(top, "gen/2", "y\n");
            rm(top, "gen/3");
            if before == 990 {
                (0..20).for_each(|i| write(top, &format!("gen/new{i}"), "x\n"));
            } else {
                (10..30).for_each(|i| rm(top, &format!("gen/{i}")));
            }
            let is = |p: &str, there| (p.to_owned(), there);
            let wanted = if before == 990 {
                vec![is("a.txt", true), is("gen/2", false), is("gen/3", false)]
            } else {
                // What they were is not known: these were written.
                vec![is("a.txt", true), is("gen/1", true), is("gen/2", true)]
            };
            // Both while it works and when it is done.
            assert_eq!(named(&t.list()[0]), wanted);
            let done = t.end(Some("c1"), &l()).expect("ended").expect("changed");
            assert_eq!(named(&done), wanted, "{before}");
            assert_eq!(done.files[0].added, Some(1), "counted all the same");
            let back = undo(t, &done);
            let kept: Vec<_> = back.kept.iter().map(|k| k.0.as_str()).collect();
            if before == 990 {
                assert_eq!(kept, ["gen/2"]);
                assert!(top.join("gen/3").exists());
            } else {
                assert_eq!(kept, ["gen/1", "gen/2"]);
            }
        }
        // The turn has git ignore them.
        let (_dir, own) = repo();
        mkdir(own.path(), "gen");
        for i in 0..5 {
            write(own.path(), &format!("gen/{i}"), "x\n");
        }
        a_moment();
        let t = turns(&own);
        let done = turn(&t, &own, |top| write(top, ".gitignore", "gen/\n"));
        assert_eq!(named(&done), [(".gitignore".to_owned(), true)]);
    }

    /// A log that became very large in the turn: only its size is looked at,
    /// for it can not be what a snapshot has.
    #[cfg(unix)]
    #[test]
    fn a_file_that_grew_too_large_is_not_read() {
        let (_dir, own) = repo();
        let t = turns(&own);
        let begun = Instant::now();
        let done = turn(&t, &own, |top| {
            let log = std::fs::File::options().write(true).open(top.join("a.txt"));
            log.and_then(|f| f.set_len(32 << 30)).expect("grown");
        });
        let took = begun.elapsed();
        assert!(took < Duration::from_secs(20), "{took:?}");
        let f = &done.files[0];
        assert_eq!((f.path.as_str(), &f.after, f.there), ("a.txt", &None, true));
        let plan = t.plan(&done, None).expect("a plan");
        assert_eq!(acts(&plan), [("a.txt", &Act::Keep(Reason::NotKept))]);
    }

    /// The window and the list say why, until it works again.
    #[test]
    fn what_could_not_be_kept_is_written_down() {
        let (_dir, own) = repo();
        let top = own.path();
        let t = turns(&own);
        let claude = agent(&own, "claude", "c1");
        let none = Limits {
            time: Some(Duration::ZERO),
            ..l()
        };
        assert!(t.begin(&claude, &none).is_err());
        let f = t.failed(7).expect("written down");
        assert_eq!((f.who.as_deref(), f.end), (Some("claude"), false));
        assert!(f.why.contains("no time to read"), "{}", f.why);
        // Without a turn there is nothing to say at its end.
        assert_eq!(t.end(Some("c9"), &none).expect("nothing"), None);
        t.begin(&claude, &l()).expect("begun").expect("new");
        assert_eq!(t.failed(7), None);
        // The end is not kept: it is over when somebody looks.
        write(top, "a.txt", "x\n");
        assert!(t.end(Some("c1"), &none).is_err());
        assert!(t.failed(7).is_some_and(|f| f.end));
        assert_eq!(t.list()[0].closed, Closed::Open);
        t.end_abandoned().expect("ended");
        assert_eq!(t.list()[0].closed, Closed::NextPrompt);
        // Neither is the next prompt: then the end of that is not certain.
        t.begin(&claude, &l()).expect("begun").expect("new");
        write(top, "a.txt", "y\n");
        assert!(t.end(Some("c1"), &none).is_err());
        assert!(t.begin(&claude, &none).is_err());
        let done = t.end(Some("c1"), &l()).expect("ended").expect("changed");
        assert_eq!(done.closed, Closed::NextPrompt);
        assert_eq!(t.failed(7), None);
    }

    /// Also where no agent works any more, and where the checkout is gone.
    #[test]
    fn every_repository_is_cleaned() {
        let keep = Keep::default();
        let (dir, own) = repo();
        let state = dir.path().join("state");
        assert!(!is_cleaning_due(&state), "there is nothing");
        clean_all(&state, &keep);
        assert!(!state.exists());
        let others: Vec<_> = ["idle", "lost", "bare"]
            .map(|name| {
                let top = dir.path().join(name);
                mkdir(&top, "");
                git(&top, &["init", "-q"]);
                write(&top, "a.txt", "a\n");
                let own = Own::find(&top).expect("a checkout");
                let t = Turns::open(&state, &own).expect("opened");
                let done = turn(&t, &own, |top| write(top, "a.txt", "x\n"));
                (top, t, done)
            })
            .into();
        let t = turns(&own);
        turn(&t, &own, |top| write(top, "a.txt", "x\n"));
        assert!(is_cleaning_due(&state));
        let older = |file: &Path| {
            let f = std::fs::File::options().write(true).open(file);
            let old = SystemTime::now() - 8 * 24 * HOUR;
            f.and_then(|f| f.set_modified(old)).expect("older");
        };
        for (_, t, done) in &others {
            let mut old = done.clone();
            old.before.at -= 8 * DAY;
            t.save(&old).expect("saved");
        }
        // The folder of one is gone, and the other has only its git folder
        // left, where nobody would look for it.
        std::fs::remove_dir_all(&others[1].0).expect("remove");
        std::fs::rename(others[2].0.join(".git"), dir.path().join("git")).expect("moved");
        let whose = others[2].1.shots.dir().join(WHOSE);
        let there = dir.path().join("git");
        std::fs::write(whose, there.as_os_str().as_encoded_bytes()).expect("write");
        clean_all(&state, &keep);
        assert!(!is_cleaning_due(&state));
        assert!(others[0].1.all().0.is_empty() && t.all().0.len() == 1);
        // A disk that is not there can come back, and the next snapshot goes
        // on with the last one.
        assert!(others.iter().all(|(_, t, _)| t.shots.dir().is_dir()));
        for (_, t, _) in &others {
            for e in std::fs::read_dir(t.shots.dir()).expect("list").flatten() {
                if e.path().is_file() {
                    older(&e.path());
                } else {
                    let _ = std::fs::remove_dir_all(e.path());
                }
            }
        }
        clean_all(&state, &keep);
        assert!(others.iter().all(|(_, t, _)| !t.shots.dir().exists()));
        assert!(!others[0].0.join(".git/termos").exists());
        assert!(there.join("HEAD").exists() && !there.join("termos").exists());
        assert_eq!(t.list().len(), 1);
        // Nothing is to be kept at all.
        std::fs::remove_file(t.shots.dir().join("cleaned")).expect("remove");
        clean_all(&state, &Keep { days: 0, ..keep });
        assert!(!own.path().join(".git/termos").exists());
    }

    /// What the next snapshot begins with is on the disk too.
    #[test]
    fn the_last_snapshot_counts_for_the_limit() {
        let (_dir, own) = repo();
        let t = turns(&own);
        let some: String = (0..3000).map(|i| format!("{}\n", i * i)).collect();
        write(own.path(), "new", &some);
        t.shots.take(&l()).expect("a snapshot");
        let held = t.shots.lock(None).expect("the lock");
        let bytes = t.shots.sweep(&held, &BTreeSet::new(), HOUR);
        assert!(bytes.expect("swept") > 5000);
    }

    #[test]
    fn a_turn_that_is_still_open_or_was_interrupted_is_undone_too() {
        let (_dir, own) = repo();
        let top = own.path();
        let t = turns(&own);
        let before = disk(top);
        let open = t.begin(&agent(&own, "claude", "c1"), &l()).expect("begun");
        write(top, "a.txt", "x\n");
        write(top, "b.txt", "x\n");
        let work = disk(top);
        let back = undo(&t, &open.expect("new"));
        assert_eq!(disk(top), before);
        // It is told that somebody else changed files.
        let list = t.list();
        assert_eq!(list[1].beside, ["undo"]);
        assert_eq!(back.turn.beside, ["claude"]);
        // As if TermOS had been ended in the middle of the undo.
        let mut half = back.turn.clone();
        (half.closed, half.after) = (Closed::Open, None);
        t.save(&half).expect("saved");
        write(top, "c.txt", "somebody's\n");
        let writing = ".termos-0123456789abcdef.tmp";
        write(top, writing, "hal");
        // It was at the other file, and what it took out is kept. Of what
        // somebody wrote in that moment there is no copy.
        let (kept, theirs) = (
            ".termos-1123456789abcdef.old",
            ".termos-2123456789abcdef.old",
        );
        write(top, kept, "x\n");
        write(top, theirs, "somebody's\n");
        let plan = t.plan(&half, None).expect("a plan");
        assert!(!top.join(writing).exists() && !top.join(kept).exists());
        assert_eq!(disk(top)[theirs], "somebody's\n");
        rm(top, theirs);
        assert_eq!(plan.steps.len(), 2);
        t.undo(&plan, &BTreeSet::new()).expect("undone");
        rm(top, "c.txt");
        assert_eq!(disk(top), work);
        // The next prompt ends it.
        write(top, writing, "hal");
        t.begin(&agent(&own, "codex", "x"), &l()).expect("begun");
        assert!(!top.join(writing).exists());
        let half = t.all().0.into_iter().find(|t| t.id == half.id);
        assert!(half.is_none_or(|t| t.closed == Closed::NextPrompt));
    }

    #[cfg(unix)]
    #[test]
    fn programs_and_private_files_stay_so() {
        use crate::snapshots::tests::chmod;
        use std::os::unix::fs::PermissionsExt as _;
        let (_dir, own) = repo();
        let top = own.path();
        let mode = |f: &str| {
            let m = std::fs::metadata(top.join(f)).expect("there");
            m.permissions().mode() & 0o777
        };
        for (f, m) in [
            ("run.sh", 0o755),
            ("key.pem", 0o600),
            ("own.sh", 0o700),
            ("t.sh", 0o755),
        ] {
            write(top, f, "x\n");
            chmod(&top.join(f), m);
        }
        let t = turns(&own);
        let done = turn(&t, &own, |top| {
            for f in ["run.sh", "key.pem", "own.sh"] {
                rm(top, f);
            }
            chmod(&top.join("t.sh"), 0o644);
            write(top, "a.txt", "x\n");
            chmod(&top.join("a.txt"), 0o640);
        });
        undo(&t, &done);
        assert_eq!([mode("run.sh"), mode("t.sh")], [0o755, 0o755]);
        assert_eq!([mode("key.pem"), mode("own.sh")], [0o600, 0o700]);
        // One that is there keeps what it has.
        assert_eq!(mode("a.txt"), 0o640);
    }

    /// Where `A` and `a` are one file, the new name is not in the way of
    /// the old one. (macOS and Windows.)
    #[test]
    fn a_name_that_only_changed_its_case_is_changed_back() {
        let (_dir, own) = repo();
        let top = own.path();
        if !top.join("A.TXT").exists() {
            return;
        }
        let t = turns(&own);
        let done = turn(&t, &own, |top| {
            git(top, &["mv", "a.txt", "A.txt"]);
        });
        let plan = t.plan(&done, None).expect("a plan");
        assert_eq!(plan.acts().count(), 2, "{plan:?}");
        assert!(
            t.undo(&plan, &BTreeSet::new())
                .expect("undone")
                .kept
                .is_empty()
        );
        assert_eq!(disk(top)["a.txt"], "one\ntwo\nthree\n");
        // The user edits it by its new name, and wants the old one back.
        git(top, &["reset", "-q", "--hard"]);
        // Git can have written it with other line ends.
        let was = disk(top)["a.txt"].clone();
        let done = turn(&t, &own, |top| {
            git(top, &["mv", "a.txt", "A.txt"]);
        });
        write(top, "A.txt", "edited\n");
        let plan = t.plan(&done, None).expect("a plan");
        assert_eq!(plan.kept().count(), 2, "{plan:?}");
        let all: BTreeSet<_> = plan.steps.iter().map(|s| s.path.clone()).collect();
        let back = t.undo(&plan, &all).expect("undone");
        assert!(back.kept.is_empty(), "{:?}", back.kept);
        assert_eq!(disk(top)["a.txt"], was);
        // What was edited is kept. Git still has the new name; the disk has
        // it where a file is replaced by a rename (Windows).
        let plan = t.plan(&back.turn, None).expect("a plan");
        t.undo(&plan, &all).expect("undone");
        let there = disk(top);
        let its = there
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case("a.txt"));
        let its: Vec<_> = its.map(|(_, text)| text.as_str()).collect();
        assert_eq!(its, ["edited\n"], "{there:?}");
    }

    /// Git keeps no empty folders, so it is noted which were there.
    #[test]
    fn folders_the_turn_did_not_make_stay() {
        let (_dir, own) = repo();
        let top = own.path();
        mkdir(top, "out");
        mkdir(top, "src/gen");
        mkdir(top, "elsewhere");
        write(top, ".git/info/exclude", "*.log\n");
        write(top, "x.log", "log\n");
        mkdir(top, "logs");
        write(top, "logs/x.log", "log\n");
        let t = turns(&own);
        let done = turn(&t, &own, |top| {
            write(top, "out/a", "a\n");
            mkdir(top, "src/gen/deep");
            write(top, "src/gen/deep/b", "b\n");
            mkdir(top, "made");
            write(top, "made/c", "c\n");
            write(top, "logs/d", "d\n");
        });
        // Only what matters for its files is left once it gets no more.
        assert_eq!(done.ignored, ["logs/", "x.log"]);
        t.begin(&agent(&own, "claude", "c1"), &l())
            .expect("the next");
        let done = t.list().into_iter().find(|t| t.id == done.id);
        let done = done.expect("still there");
        assert_eq!(done.ignored, ["logs/"]);
        assert_eq!(done.folders, ["logs/", "out/", "src/gen/"]);
        // Of a folder with only ignored files it is not known which.
        let back = undo(&t, &done);
        assert_eq!(back.kept, [("logs/d".into(), Reason::WasThere)]);
        assert!(top.join("logs/x.log").exists() && top.join("logs/d").exists());
        assert!(top.join("out").is_dir() && top.join("src/gen").is_dir());
        assert!(!top.join("made").exists());
    }

    #[test]
    fn cleaning_keeps_what_is_needed() {
        let (_dir, own) = repo();
        let top = own.path();
        let t = turns(&own);
        write(top, "b.txt", "v0\n");
        let list: Vec<Turn> = (1..=5)
            .map(|i| turn(&t, &own, |top| write(top, "b.txt", &format!("v{i}\n"))))
            .collect();
        let clean = |keep: &Keep, age| {
            let held = t.shots.lock(None).expect("the lock");
            t.clean_now(&held, keep, age).expect("cleaned")
        };
        let id = |i: usize| list[i].files[0].after.clone().expect("an entry").id;
        let has = |id: &str| loose(&t.shots.objects(), id).exists();
        // Nothing younger than an hour goes.
        let keep = Keep {
            turns: 2,
            ..Keep::default()
        };
        clean(&keep, HOUR);
        assert_eq!(t.list().len(), 2);
        assert!(has(&id(0)));
        clean(&keep, Duration::ZERO);
        assert!(!has(&id(0)) && !has(&id(1)) && has(&id(2)) && has(&id(3)));
        // The next snapshots and the turns that are left are whole.
        assert!(undo(&t, &list[4]).kept.is_empty());
        assert_eq!(disk(top)["b.txt"], "v4\n");
        let back = t.list();
        assert_eq!(back.len(), 3);
        // A tree that is gone does not make it forget the others.
        let tree = &back[0].before.tree;
        std::fs::remove_file(loose(&t.shots.objects(), tree)).expect("remove");
        clean(&Keep::default(), Duration::ZERO);
        assert!(undo(&t, &back[0]).kept.is_empty());
        assert_eq!(disk(top)["b.txt"], "v5\n");
        // Nothing of the turns fits: they go, the oldest first.
        let keep = Keep {
            bytes: 0,
            ..Keep::default()
        };
        clean(&keep, Duration::ZERO);
        assert!(t.list().is_empty());
        t.shots.take(&l()).expect("a snapshot");
        // Too old, also when nobody ended it.
        let mut old = t
            .begin(&agent(&own, "claude", "c1"), &l())
            .expect("begun")
            .expect("new");
        old.before.at -= 8 * 24 * 60 * 60 * 1000;
        t.save(&old).expect("saved");
        clean(&Keep::default(), HOUR);
        assert!(t.list().is_empty());
        // By itself only once an hour.
        t.clean(&Keep::default()).expect("cleaned");
        t.save(&old).expect("saved");
        t.clean(&Keep::default()).expect("not yet");
        assert_eq!(t.all().0.len(), 1);
    }

    /// When git cannot say what is needed, nothing is removed.
    #[test]
    fn cleaning_without_an_answer_removes_nothing() {
        let (_dir, own) = repo();
        let top = own.path();
        let t = turns(&own);
        let done = turn(&t, &own, |top| write(top, "b.txt", "b\n"));
        write(top, "later", "l\n");
        t.shots.take(&l()).expect("a snapshot");
        let index = std::fs::read_dir(t.shots.dir()).expect("list").flatten();
        let index = index.map(|e| e.path()).find(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("index-"))
        });
        std::fs::write(index.expect("an index"), "broken").expect("write");
        let held = t.shots.lock(None).expect("the lock");
        assert!(
            t.shots
                .sweep(&held, &BTreeSet::new(), Duration::ZERO)
                .is_err()
        );
        drop(held);
        assert!(undo(&t, &done).kept.is_empty());
        assert!(!top.join("b.txt").exists());
    }

    #[test]
    fn everything_is_forgotten() {
        let (dir, own) = repo();
        let top = own.path();
        let t = turns(&own);
        turn(&t, &own, |top| write(top, "a.txt", "x\n"));
        let other = t.shots.dir().parent().expect("a folder").join("other");
        std::fs::create_dir(&other).expect("mkdir");
        t.forget_all().expect("forgotten");
        assert!(!top.join(".git/termos").exists());
        assert!(!t.shots.dir().exists() && other.exists());
        assert!(t.list().is_empty());
        assert_eq!(disk(top)["a.txt"], "x\n");
        turn(&t, &own, |top| write(top, "a.txt", "y\n"));
        drop(dir);
    }

    /// Whoever can write into `.git` can put a link to another repository
    /// there: nothing of that one is removed.
    #[cfg(unix)]
    #[test]
    fn cleaning_and_forgetting_follow_no_link() {
        use std::os::unix::fs::symlink;
        let (dir, own) = repo();
        let (_other, theirs) = repo();
        let objects = theirs.path().join(".git/objects");
        let before = disk(&objects);
        let sweep = |t: &Turns| {
            let held = t.shots.lock(None).expect("the lock");
            t.clean_now(&held, &Keep::default(), Duration::ZERO)
        };
        let ours = own.path().join(".git/termos");
        for deep in [false, true] {
            let t = turns(&own);
            turn(&t, &own, |top| write(top, "a.txt", &format!("{deep}\n")));
            if deep {
                for two in std::fs::read_dir(&objects).expect("list").flatten() {
                    let at = ours.join("objects").join(two.file_name());
                    let _ = std::fs::remove_dir_all(&at);
                    symlink(two.path(), at).expect("link");
                }
            } else {
                std::fs::remove_dir_all(&ours).expect("remove");
                symlink(theirs.path().join(".git"), &ours).expect("link");
            }
            let _ = sweep(&t);
            assert_eq!(disk(&objects), before, "{deep}");
            let _ = t.forget_all();
            assert_eq!(disk(&objects), before, "{deep}");
            assert!(ours.symlink_metadata().is_err(), "{deep}");
        }
        drop(dir);
    }

    /// The files of a turn that are only counted keep their permissions.
    #[cfg(unix)]
    #[test]
    fn private_files_among_very_many_stay_so() {
        use crate::snapshots::tests::chmod;
        use std::os::unix::fs::PermissionsExt as _;
        let (_dir, own) = repo();
        let top = own.path();
        mkdir(top, "many");
        for i in 0..MOST_FILES {
            write(top, &format!("many/{i}"), "");
        }
        git(top, &["add", "-A"]);
        write(top, "z.key", "a key\n");
        chmod(&top.join("z.key"), 0o600);
        let t = turns(&own);
        let done = turn(&t, &own, |top| {
            rm(top, "many");
            rm(top, "z.key");
        });
        assert_eq!(done.more, 1);
        undo(&t, &done);
        let m = std::fs::metadata(top.join("z.key")).expect("there");
        assert_eq!(m.permissions().mode() & 0o777, 0o600);
    }

    /// The agent commits over the last commit, and what only that one had is
    /// thrown away: the rest of its turn can still be taken back.
    #[test]
    fn a_turn_that_loses_a_file_keeps_the_others() {
        let (_dir, own) = repo();
        let top = own.path();
        write(top, "mine", "mine\n");
        let t = turns(&own);
        let done = turn(&t, &own, |top| {
            rm(top, "mine");
            write(top, "a.txt", "changed\n");
            git(top, &["commit", "-q", "-a", "--amend", "-m", "other"]);
            git(top, &["reflog", "expire", "--expire=now", "--all"]);
            git(top, &["gc", "-q", "--prune=now"]);
        });
        let back = undo(&t, &done);
        assert_eq!(back.kept, [("a.txt".into(), Reason::Lost)]);
        assert_eq!(disk(top)["mine"], "mine\n");
    }

    /// A broken disk: one of the user's objects is there and cannot be read.
    #[test]
    fn a_broken_object_stops_no_turn() {
        let (_dir, own) = repo();
        let top = own.path();
        let lines: String = (0..5000).map(|i| format!("{}\n", i * i % 977)).collect();
        write(top, "broken", &lines);
        git(top, &["add", "-A"]);
        git(top, &["commit", "-q", "-m", "second"]);
        let id = git(top, &["rev-parse", "HEAD:broken"]);
        let t = turns(&own);
        let begin = || t.begin(&agent(&own, "claude", "c1"), &l());
        begin().expect("begun");
        write(top, "broken", "changed\n");
        write(top, "a.txt", "changed\n");
        let object = loose(&top.join(".git/objects"), id.trim());
        let bytes = std::fs::read(&object).expect("read");
        std::fs::remove_file(&object).expect("remove");
        std::fs::write(&object, &bytes[..bytes.len() / 2]).expect("write");
        // The next prompt ends the turn.
        begin().expect("begun");
        let done = t.list().pop().expect("a turn");
        assert_eq!((done.closed, done.files.len()), (Closed::NextPrompt, 2));
        let back = undo(&t, &done);
        assert_eq!(back.done, ["a.txt"]);
        assert_eq!(back.kept, [("broken".into(), Reason::Lost)]);
    }

    /// As if TermOS had been ended in the middle of an undo, and git has
    /// lost the tree it began with: what it replaced is still on record.
    #[test]
    fn an_interrupted_undo_is_not_forgotten() {
        let (_dir, own) = repo();
        let top = own.path();
        let t = turns(&own);
        let done = turn(&t, &own, |top| write(top, "a.txt", "agent\n"));
        let mut half = undo(&t, &done).turn;
        (half.closed, half.after) = (Closed::Open, None);
        t.save(&half).expect("saved");
        std::fs::remove_file(loose(&t.shots.objects(), &half.before.tree)).expect("remove");
        write(top, "b.txt", "b\n");
        t.begin(&agent(&own, "codex", "x"), &l()).expect("begun");
        let half = t.list().into_iter().find(|t| t.id == half.id);
        let half = half.expect("still there");
        assert_eq!(half.closed, Closed::NextPrompt);
        undo(&t, &half);
        assert_eq!(disk(top)["a.txt"], "agent\n");
    }

    /// A folder only the user may look into, with files that anybody may.
    #[cfg(unix)]
    #[test]
    fn a_private_folder_comes_back_private() {
        use crate::snapshots::tests::chmod;
        use std::os::unix::fs::PermissionsExt as _;
        let (_dir, own) = repo();
        let top = own.path();
        mkdir(top, "keys/deep");
        write(top, "keys/deep/id", "a key\n");
        chmod(&top.join("keys"), 0o700);
        let t = turns(&own);
        let done = turn(&t, &own, |top| rm(top, "keys"));
        undo(&t, &done);
        let m = std::fs::metadata(top.join("keys")).expect("there");
        assert_eq!(m.permissions().mode() & 0o777, 0o700);
    }

    /// A record this version cannot read (a later one wrote it) may name
    /// what nobody else does.
    #[test]
    fn cleaning_waits_for_records_it_cannot_read() {
        let (_dir, own) = repo();
        let t = turns(&own);
        let done = turn(&t, &own, |top| write(top, "a.txt", "x\n"));
        let file = t.file(&done.id);
        let body = std::fs::read_to_string(&file).expect("read");
        let later = body.replace("\"ended\"", "\"some-new-way\"");
        assert_ne!(body, later);
        std::fs::write(&file, later).expect("write");
        let halves = [t.folder(), t.shots.dir().to_owned()].map(|d| d.join("x.json.1.tmp"));
        for h in &halves {
            std::fs::write(h, "half").expect("write");
        }
        write(own.path(), "a.txt", "y\n");
        t.shots.take(&l()).expect("a snapshot");
        let clean = || {
            let held = t.shots.lock(None).expect("the lock");
            t.clean_now(&held, &Keep::default(), Duration::ZERO)
                .expect("cleaned");
        };
        clean();
        assert!(halves.iter().all(|h| !h.exists()));
        let e = done.files[0].after.clone().expect("an entry");
        assert!(loose(&t.shots.objects(), &e.id).exists());
        // It does not stay for ever.
        let old = SystemTime::now() - 8 * 24 * HOUR;
        let f = std::fs::File::options().write(true).open(&file);
        f.and_then(|f| f.set_modified(old)).expect("older");
        clean();
        assert!(!file.exists());
        assert!(!loose(&t.shots.objects(), &e.id).exists());
    }

    #[test]
    fn a_turn_of_another_checkout_is_refused_and_many_files_are_counted() {
        let (dir, own) = repo();
        let there = dir.path().join("fix");
        let to = there.display().to_string();
        git(own.path(), &["worktree", "add", "-q", "-b", "fix", &to]);
        let linked = Own::find(&there).expect("a checkout");
        let (a, b) = (turns(&own), turns(&linked));
        let done = turn(&b, &linked, |top| write(top, "a.txt", "x\n"));
        assert!(a.list().is_empty() && b.list() == [done.clone()]);
        assert!(a.plan(&done, None).is_err());
        let plan = b.plan(&done, None).expect("a plan");
        assert!(a.undo(&plan, &BTreeSet::new()).is_err());
        // More files than are recorded, all taken back.
        for d in ["p", "q", "r"] {
            mkdir(own.path(), d);
        }
        let done = turn(&a, &own, |top| {
            for i in 0..MOST_FILES + 5 {
                let d = ["p", "q", "r"][i % 3];
                write(top, &format!("{d}/{i}"), "");
            }
        });
        assert_eq!((done.files.len(), done.more), (MOST_FILES, 5));
        let back = undo(&a, &done);
        assert_eq!((back.done.len(), back.kept.len()), (MOST_FILES + 5, 0));
        assert!(own.path().join("p").is_dir());
        assert_eq!(disk(own.path()).len(), 5);
        // As if that had been interrupted: it has its files, and no others.
        let mut half = back.turn;
        (half.closed, half.after) = (Closed::Open, None);
        a.save(&half).expect("saved");
        write(own.path(), "0", "somebody's\n");
        a.begin(&agent(&own, "codex", "x"), &l()).expect("begun");
        let half = a.list().into_iter().find(|t| t.id == half.id);
        let half = half.expect("still there");
        assert_eq!((half.files.len(), half.more), (MOST_FILES + 5, 0));
        assert!(half.files.iter().all(|f| f.path != "0"));
    }

    #[test]
    fn a_record_of_something_else_is_none() {
        let (_dir, own) = repo();
        let t = turns(&own);
        let done = turn(&t, &own, |top| write(top, "a.txt", "x\n"));
        std::fs::write(t.file("broken"), "{").expect("write");
        std::fs::copy(t.file(&done.id), t.file("another")).expect("copy");
        assert_eq!(t.list(), [done]);
    }

    // ------------------------------------------------ any three moments

    use proptest::prelude::*;

    /// What a name in the checkout is at a moment.
    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Is {
        Nothing,
        Text(Vec<u8>),
        Large(u8),
        /// A folder with files in it.
        Folder(BTreeMap<&'static str, Vec<u8>>),
        /// (On Windows only who may make them can.)
        Link(&'static str),
    }

    fn text() -> impl Strategy<Value = Vec<u8>> {
        // Lines that differ, so that some merges work out.
        prop::collection::vec(0u8..3, 6).prop_map(|v| {
            v.iter()
                .enumerate()
                .flat_map(|(i, n)| format!("{i} {}\n\n\n", "x".repeat(*n as usize)).into_bytes())
                .collect()
        })
    }

    fn is() -> impl Strategy<Value = Is> {
        let inside = prop::collection::btree_map(
            prop::sample::select(vec!["f", "g.log", "h.tmp"]),
            text(),
            0..3,
        );
        prop_oneof![
            2 => Just(Is::Nothing),
            6 => text().prop_map(Is::Text),
            1 => (0u8..3).prop_map(Is::Large),
            2 => inside.prop_map(Is::Folder),
            u32::from(cfg!(unix)) => prop::sample::select(vec!["a", "nowhere", "../out"]).prop_map(Is::Link),
        ]
    }

    const NAMES: [&str; 5] = ["a", "b", "c.log", "d.tmp", "e"];
    const IGNORED: [&str; 5] = ["", "*.log\n", "*.tmp\n", "*.log\n*.tmp\n", "e\nb/f\n"];

    fn moment() -> impl Strategy<Value = (Vec<Is>, usize)> {
        (prop::collection::vec(is(), NAMES.len()), 0..IGNORED.len())
    }

    fn become_(top: &Path, (all, ignored): &(Vec<Is>, usize)) {
        write(top, ".gitignore", IGNORED[*ignored]);
        for (name, is) in NAMES.iter().zip(all) {
            let p = top.join(name);
            if p.symlink_metadata().is_ok() {
                rm(top, name);
            }
            match is {
                Is::Nothing => {}
                Is::Text(t) => std::fs::write(&p, t).expect("write"),
                Is::Large(n) => {
                    std::fs::write(&p, [b'0' + n]).expect("write");
                    let f = std::fs::File::options().write(true).open(&p);
                    f.expect("open").set_len(l().file + 1).expect("longer");
                }
                Is::Folder(f) => {
                    std::fs::create_dir(&p).expect("mkdir");
                    for (n, t) in f {
                        std::fs::write(p.join(n), t).expect("write");
                    }
                }
                #[cfg(unix)]
                Is::Link(to) => std::os::unix::fs::symlink(to, &p).expect("link"),
                #[cfg(not(unix))]
                Is::Link(to) => unreachable!("{to}"),
            }
        }
    }

    proptest! {
        #[test]
        fn anything_is_read_without_a_panic(
            text in r"([a-z0-9./ :'\t\n\x00\\-]|\.git|warning: |core\.|100644 |160000 ){0,60}",
            bytes in prop::collection::vec(any::<u8>(), 0..200),
        ) {
            fuzz(text.as_bytes());
            fuzz(&bytes);
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            // Each is some seventy runs of git, which take long on Windows.
            cases: std::env::var("PROPTEST_CASES")
                .map_or(if cfg!(windows) { 6 } else { 40 }, |n| n.parse().expect("a number")),
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        /// Whatever was there before the turn, after it and now: undoing
        /// loses nothing that is not kept, and can be undone.
        #[test]
        fn undo_never_loses_what_is_not_kept(
            before in moment(),
            after in moment(),
            now in moment(),
            same in prop::collection::vec(0u8..4, NAMES.len()),
            late in prop::option::of((0..NAMES.len(), text())),
            anyway in any::<bool>(),
        ) {
            let (dir, own) = repo();
            let top = own.path();
            let out = dir.path().join("out");
            std::fs::create_dir(&out).expect("mkdir");
            std::fs::write(out.join("f"), "elsewhere\n").expect("write");
            let t = turns(&own);
            become_(top, &before);
            t.begin(&agent(&own, "claude", "c1"), &l()).expect("begun").expect("new");
            become_(top, &after);
            let done = t.end(Some("c1"), &l()).expect("ended");
            // Often nobody touched a file since.
            let mut now = now;
            for (i, s) in same.iter().enumerate().filter(|(_, s)| **s > 0) {
                let _ = s;
                now.0[i] = after.0[i].clone();
            }
            become_(top, &now);
            if let Some(done) = done {
                let plan = t.plan(&done, None).expect("a plan");
                if let Some((i, text)) = &late
                    && !top.join(NAMES[*i]).is_dir()
                {
                    let _ = std::fs::remove_file(top.join(NAMES[*i]));
                    std::fs::write(top.join(NAMES[*i]), text).expect("write");
                }
                let was = disk(top);
                let insist = if anyway {
                    plan.steps.iter().map(|s| s.path.clone()).collect()
                } else {
                    BTreeSet::new()
                };
                let back = t.undo(&plan, &insist).expect("undone");
                let is = disk(top);
                prop_assert!(is.keys().all(|k| !k.contains(".tmp.") && !k.contains(".termos-")));
                let changed: BTreeSet<&str> = back.done.iter().map(String::as_str).collect();
                for (path, content) in &was {
                    if is.get(path) == Some(content) || path.ends_with('/') {
                        continue;
                    }
                    // It is another one now, so TermOS has it.
                    prop_assert!(changed.contains(path.as_str()), "{path} was not named");
                    let f = back.turn.files.iter().find(|f| f.path == *path);
                    let e = f.and_then(|f| f.before.clone());
                    prop_assert!(e.is_some(), "{path} is not in the record");
                    let e = e.expect("just seen");
                    prop_assert!(loose(&t.shots.objects(), &e.id).exists(), "{path}");
                    let to = tempfile::tempdir().expect("tempdir");
                    let ids = BTreeSet::from([e.id.clone()]);
                    let there = t.shots.contents(&ids, to.path()).expect("contents");
                    prop_assert!(there.contains_key(&e.id), "{path} is gone");
                    let bytes = std::fs::read(&there[&e.id]).expect("read");
                    let bytes = String::from_utf8_lossy(&bytes);
                    let had = content.strip_prefix("-> ").unwrap_or(content);
                    prop_assert_eq!(bytes.as_ref(), had, "{}", path);
                }
                // What was kept is as it was.
                for (path, why) in &back.kept {
                    prop_assert_eq!(is.get(path), was.get(path), "{} {}", path, why);
                }
                // What was undone is as before the turn, or merged.
                let kept = crate::snapshots::tests::held(&t.shots, &done.before.tree);
                for s in plan.steps.iter().filter(|s| changed.contains(s.path.as_str())) {
                    if matches!(s.act, Act::Merge(_)) {
                        continue;
                    }
                    let old = kept.get(&s.path).map(|(mode, b)| {
                        let text = String::from_utf8_lossy(b).into_owned();
                        if mode == "120000" { format!("-> {text}") } else { text }
                    });
                    prop_assert_eq!(is.get(&s.path), old.as_ref(), "{}", &s.path);
                }
                prop_assert_eq!(
                    std::fs::read_to_string(out.join("f")).expect("there"),
                    "elsewhere\n"
                );
                // Without the user's own git, all of it comes back.
                if !back.done.is_empty() {
                    let again = undo(&t, &back.turn);
                    let is = disk(top);
                    let stays: BTreeSet<&str> =
                        again.kept.iter().map(|(p, _)| p.as_str()).collect();
                    for (path, content) in &was {
                        if !path.ends_with('/') && !stays.contains(path.as_str()) {
                            prop_assert_eq!(is.get(path), Some(content), "{}", path);
                        }
                    }
                    // Only what is ignored after the undo stays behind.
                    for (path, why) in &again.kept {
                        prop_assert!(
                            matches!(why, Reason::NotKept | Reason::InTheWay(_) | Reason::WasThere),
                            "{path}: {why}"
                        );
                    }
                }
            }
        }
    }
}
