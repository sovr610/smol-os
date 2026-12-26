// SPDX-License-Identifier: GPL-3.0-or-later
//! The review window: a worktree's (`worktree.review`, M12a, D-114) or any
//! git folder's (`review.open`, M14c, D-139).
//!
//! The files that changed, against a worktree's base, the last commit or a
//! branch; each file's diff; and comments on lines that go to the agent
//! that works there as its next message. Files are listed in the order to
//! read them ([`crate::order`]), can be marked read until they change again
//! ([`crate::marks`]), and open in the editor at the line. From a worktree
//! it is committed, merged, opened as a pull request, archived or
//! discarded; from the user's own checkout only committed. Each runs
//! `termos …` in a window of its own, where git's editor, hooks and
//! questions work as in any terminal.
//!
//! Its git work runs on threads; while the window is on screen it looks
//! again every few seconds, less often where git is slow, so the agent's
//! edits show as they land.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ratatui_core::buffer::Buffer;
use ratatui_core::layout::Rect as TuiRect;
use termos_core::app::{AgentSaid, App, AppEffect, AppWaker, tui_style};
use termos_core::input::{KeyCode, KeyEvent, Mods, MouseButton, MouseEvent, MouseKind};
use termos_render::cell::{Attrs, Style};
use termos_render::color::Color;
use termos_render::theme::{Theme, ThemeColors};
use unicode_width::UnicodeWidthStr;

use crate::changes::{self, Cache, Change, Changes, DiffLine, LineKind, Since};
use crate::check_words::{self, Failure, Standing};
use crate::checkout::{self, Checkout, Own};
use crate::checks::{Outcome, Record, Records};
use crate::marks::Marks;
use crate::order::{self, Kind};
use crate::snapshots::{Glance, LeftOut, Shot, Shots, Why};
use crate::turns::{Turn, Turns};
use crate::worktrees::{Worktree, WorktreeError};

/// How often the window looks for new changes while it is on screen.
const REFRESH: Duration = Duration::from_secs(3);
/// A look that takes long is followed by a wait this many times longer, so
/// git is busy a tenth of the time at most.
const REST: u32 = 9;
/// The longest wait.
const LONGEST: Duration = Duration::from_secs(60);

/// What is reviewed.
#[derive(Debug, Clone)]
pub enum Subject {
    /// A worktree TermOS made.
    Worktree(Box<Worktree>),
    /// The user's own checkout.
    Own(Own),
}

impl Subject {
    fn checkout(&self) -> &dyn Checkout {
        match self {
            Self::Worktree(w) => w.as_ref(),
            Self::Own(o) => o,
        }
    }

    fn worktree(&self) -> Option<&Worktree> {
        match self {
            Self::Worktree(w) => Some(w),
            Self::Own(_) => None,
        }
    }
}

/// Where the git work comes from (the checkout itself, or a fixture).
pub trait Source: Send + Sync {
    fn changes(&self, since: &Since) -> Result<Changes, String>;
    fn diff(&self, change: &Change, start: &str) -> Result<Vec<DiffLine>, String>;
    /// [`changes::print`]
    fn print(&self, change: &Change) -> Option<String>;
    /// [`changes::generated`]
    fn generated(&self, paths: &[&str]) -> Vec<String>;
    /// [`checkout::base_of`]
    fn base(&self, branch: Option<&str>) -> Option<String>;
    /// What the project's checks said last.
    fn checks(&self) -> Checked {
        Checked::default()
    }
    /// Whether an agent's turn is kept here, to compare with.
    fn has_turn(&self) -> bool {
        false
    }
}

/// How the project's checks stand on the code that is reviewed (D-141).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Checked {
    /// The last time they ran on this very code, else on other code.
    pub record: Option<Record>,
    pub current: bool,
    /// They run now, since when (Unix milliseconds).
    pub running: Option<i64>,
}

/// Git's own words come first: the command line they are about is long.
fn said(e: &WorktreeError) -> String {
    match e {
        WorktreeError::Git { message, .. } => message.clone(),
        e => e.to_string(),
    }
}

/// The checkout on disk.
struct Live {
    at: Subject,
    cache: Mutex<Cache>,
    /// [`Cache::index_file`], for diffs while a look is under way.
    index: std::sync::OnceLock<PathBuf>,
    state_dir: PathBuf,
    /// A worktree's checkout as snapshots need it, once it was found.
    own: std::sync::OnceLock<Own>,
    /// What tells which code is there, once it is needed.
    glance: Mutex<Option<Glance>>,
    kept: Mutex<Kept>,
    /// The files the last turn began with: they are in no commit, and git
    /// alone does not find them.
    turn: Mutex<Option<String>>,
}

/// What the last snapshot said. One takes many times the work of git's
/// status, so it counts until that says that something moved.
#[derive(Debug, Default)]
struct Kept {
    /// [`Cache::state`] at the last look, and whether that is still to be
    /// used.
    state: Option<u64>,
    new: bool,
    /// The id of the code.
    code: Option<String>,
    /// What changed since a turn, with its id.
    turn: Option<(String, Changes)>,
    /// The look says too little to go by ([`blind`]).
    blind: bool,
}

/// Whether something in it can change without git's status saying so.
fn blind(now: &Shot) -> bool {
    now.left_out.iter().any(|l| l.why == Why::Repository)
}

/// What two snapshots leave out and is not the same in both, by its size and
/// time. Of new files that git is not to look at nobody knows.
fn not_compared(before: &[LeftOut], now: &[LeftOut]) -> Vec<String> {
    let new = now
        .iter()
        .filter(|n| n.why == Why::New || !before.contains(n));
    let gone = before
        .iter()
        .filter(|b| now.iter().all(|n| n.path != b.path));
    new.chain(gone)
        .map(|l| match l.why {
            Why::New => format!("new files ({})", l.why.text()),
            _ => format!("{} ({})", l.path, l.why.text()),
        })
        .collect()
}

impl Live {
    fn new(at: Subject, state_dir: &Path) -> Self {
        Self {
            at,
            cache: Mutex::new(Cache::default()),
            index: std::sync::OnceLock::new(),
            state_dir: state_dir.to_owned(),
            own: std::sync::OnceLock::new(),
            glance: Mutex::new(None),
            kept: Mutex::default(),
            turn: Mutex::new(None),
        }
    }

    fn own(&self) -> Result<Own, String> {
        if let Subject::Own(o) = &self.at {
            return Ok(o.clone());
        }
        if let Some(o) = self.own.get() {
            return Ok(o.clone());
        }
        let found = Own::find(self.at.checkout().path()).map_err(|e| said(&e))?;
        Ok(self.own.get_or_init(|| found).clone())
    }

    fn shots(&self) -> Result<Shots, String> {
        Shots::open(&self.state_dir, &self.own()?).map_err(|e| e.to_string())
    }

    fn kept(&self) -> std::sync::MutexGuard<'_, Kept> {
        self.kept
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Git's own look, which also says whether anything moved.
    fn status(&self, since: &Since) -> Result<Changes, String> {
        let mut cache = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let found = changes::look(self.at.checkout(), since, &mut cache);
        if let Some(f) = cache.index_file() {
            let _ = self.index.set(f);
        }
        // Of the repositories inside git's status says nothing here.
        let state = cache
            .state()
            .filter(|_| found.as_ref().is_ok_and(|c| !c.submodules));
        let mut kept = self.kept();
        if state.is_none() || state != kept.state || kept.blind {
            *kept = Kept::default();
        }
        (kept.state, kept.new) = (state, true);
        found.map_err(|e| said(&e))
    }

    /// `f` with the files as they are now, which leaves nothing in the
    /// repository.
    fn now<T>(
        &self,
        f: impl FnOnce(&Shots, &Shot, &Glance) -> Result<T, String>,
    ) -> Result<T, String> {
        let shots = self.shots()?;
        let mut slot = self
            .glance
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let glance = match slot.as_mut() {
            Some(g) => g,
            None => slot.insert(Glance::new()),
        };
        let shot = shots.glance(glance).map_err(|e| e.to_string())?;
        f(&shots, &shot, glance)
    }

    /// The id of the code as it is.
    fn code(&self) -> Option<String> {
        // By the look at the changes just before this.
        if !std::mem::take(&mut self.kept().new) {
            let _ = self.status(&Since::LastCommit);
            self.kept().new = false;
        }
        if let Some(id) = &self.kept().code {
            return Some(id.clone());
        }
        let found = self.now(|_, now, _| Ok((now.id(), blind(now))));
        let (id, blind) = found.ok()?;
        let mut kept = self.kept();
        (kept.code, kept.blind) = (Some(id.clone()), blind);
        Some(id)
    }

    fn last_turn(&self) -> Option<Turn> {
        Turns::open(&self.state_dir, &self.own().ok()?).ok()?.last()
    }

    /// The files since the last agent's turn began.
    fn turn_changes(&self) -> Result<Changes, String> {
        let turn = self
            .last_turn()
            .ok_or("No agent's turn is kept here (any more)")?;
        // Only to know whether anything moved; when it cannot say so, the
        // snapshot is a new one.
        let _ = self.status(&Since::LastCommit);
        if let Some((id, changes)) = &self.kept().turn
            && *id == turn.id
        {
            return Ok(changes.clone());
        }
        let at = self.at.checkout();
        let (mut files, left_out, code, blind) = self.now(|shots, now, g| {
            let files = shots
                .changes(&turn.before.tree, &now.tree, Some(g))
                .map_err(|e| e.to_string())?;
            let left_out = not_compared(&turn.before.left_out, &now.left_out);
            Ok((files, left_out, now.id(), blind(now)))
        })?;
        for f in &mut files {
            f.stamp = changes::stamp(at.path(), f);
        }
        files.sort_by(|a, b| a.path.cmp(&b.path));
        if let Ok(mut t) = self.turn.lock() {
            *t = Some(turn.before.tree.clone());
        }
        let changes = Changes {
            branch: crate::worktrees::current_branch_at(at.path()),
            merge_base: turn.before.tree.clone(),
            turn: Some((turn.who, turn.before.at)),
            not_compared: left_out,
            files,
            ..Changes::default()
        };
        let mut kept = self.kept();
        (kept.code, kept.blind) = (Some(code), blind);
        kept.turn = Some((turn.id, changes.clone()));
        Ok(changes)
    }
}

impl Source for Live {
    fn changes(&self, since: &Since) -> Result<Changes, String> {
        if *since == Since::LastTurn {
            return self.turn_changes();
        }
        self.status(since)
    }
    fn diff(&self, change: &Change, start: &str) -> Result<Vec<DiffLine>, String> {
        if self.turn.lock().is_ok_and(|t| t.as_deref() == Some(start)) {
            let id = |s: &str| (!s.is_empty()).then(|| s.to_owned());
            return self.now(|shots, _, g| {
                shots
                    .diff(
                        id(&change.old).as_deref(),
                        id(&change.new).as_deref(),
                        Some(g),
                    )
                    .map_err(|e| e.to_string())
            });
        }
        let index = self.index.get().map(PathBuf::as_path);
        changes::file_diff(self.at.checkout(), change, start, index).map_err(|e| said(&e))
    }
    fn print(&self, change: &Change) -> Option<String> {
        changes::print(self.at.checkout().path(), change)
    }
    fn generated(&self, paths: &[&str]) -> Vec<String> {
        changes::generated(self.at.checkout(), paths)
    }
    fn base(&self, branch: Option<&str>) -> Option<String> {
        checkout::base_of(self.at.checkout(), branch)
    }
    fn checks(&self) -> Checked {
        let records = Records::new(&self.state_dir, self.at.checkout().path());
        let running = records.running();
        let Some(latest) = records.latest() else {
            return Checked {
                running,
                ..Checked::default()
            };
        };
        // Only now is it worth knowing which code this is.
        let here = self.code().and_then(|c| records.for_code(&c));
        Checked {
            current: here.is_some(),
            record: Some(here.unwrap_or(latest)),
            running,
        }
    }
    fn has_turn(&self) -> bool {
        self.last_turn().is_some()
    }
}

/// A comment on a line (or a whole file).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Comment {
    pub path: String,
    /// "line 12", "removed line 7"; empty for the file.
    pub at: String,
    /// The line it is about.
    pub quote: String,
    pub text: String,
}

/// What a look found.
struct Look {
    changes: Result<Changes, String>,
    /// The paths asked about for the first time, and which of them the
    /// repository calls generated.
    asked: Vec<String>,
    generated: Vec<String>,
    /// The files marked read that may have changed: their stamp and print.
    prints: Vec<(String, u64, Option<String>)>,
    checks: Checked,
    has_turn: bool,
    took: Duration,
}

/// A file's diff as shown.
struct Shown {
    path: String,
    lines: Result<Vec<DiffLine>, String>,
    /// What it is the diff of, to mark it read ([`changes::print`]), and the
    /// [`Change::stamp`] it had then.
    print: Option<String>,
    stamp: u64,
}

enum Done {
    /// For the comparison it was asked for.
    Look(Since, Box<Look>),
    Diff(Since, Shown),
    Base(Option<String>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Focus {
    Files,
    Diff,
}

/// A row of the file list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Row {
    /// By its place in [`Changes::files`].
    File(usize),
    /// Lock and generated files, folded or not.
    Fold,
}

type Button = (String, char);

pub struct ReviewApp {
    subject: Subject,
    since: Since,
    /// What `b` goes to from the last commit, once known.
    other: Option<Since>,
    source: Arc<dyn Source>,
    changes: Option<Result<Changes, String>>,
    /// Why the last look failed, while an earlier one is shown.
    trouble: Option<String>,
    rows: Vec<Row>,
    /// The row selected.
    selected: usize,
    file_top: usize,
    /// By path instead of by what to read first.
    by_path: bool,
    /// Lock and generated files are listed.
    unfolded: bool,
    /// What each file was when it was first seen, so that rows stay where
    /// they are while an agent works.
    ranks: HashMap<String, (Kind, u32)>,
    marks: Marks,
    /// What the files marked read are now.
    prints: HashMap<String, (u64, Option<String>)>,
    /// What the project's checks said.
    checks: Checked,
    /// The end of what they printed is shown in place of a diff.
    output: bool,
    /// An agent's turn is kept here.
    has_turn: bool,
    /// What the agents here said last, and the files that does not name.
    said: Vec<AgentSaid>,
    unnamed: HashSet<String>,
    /// The selected file's diff.
    diff: Option<Shown>,
    /// One is being read; the next only after it, for what is selected then.
    loading: bool,
    /// How often in a row the selected file's diff failed: read again once by
    /// itself, and with `r`.
    failed: u8,
    /// A look is under way; `r` pressed meanwhile looks again after it.
    looking: bool,
    again: bool,
    cursor: usize,
    diff_top: usize,
    focus: Focus,
    comments: Vec<Comment>,
    /// A comment being typed: what it is about, as it was when it was begun,
    /// and its text.
    typing: Option<Comment>,
    message: Option<String>,
    /// Asked once whether to close with comments not sent.
    closing: bool,
    inbox: Arc<Mutex<Vec<Done>>>,
    waker: Arc<Mutex<Option<AppWaker>>>,
    pending: usize,
    inline: bool,
    next_look: Option<Instant>,
    /// Where each button was drawn: (x, width, key).
    button_spans: Vec<(u16, u16, char)>,
    /// Rows of the last drawing: the list's top, its height.
    body: (u16, u16),
    files_width: u16,
}

impl std::fmt::Debug for ReviewApp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReviewApp")
            .field("checkout", &self.subject.checkout().label())
            .finish_non_exhaustive()
    }
}

pub(crate) fn width(text: &str) -> u16 {
    u16::try_from(UnicodeWidthStr::width(text)).unwrap_or(u16::MAX)
}

/// `text` cut to `max` columns.
pub(crate) fn fit(text: &str, max: usize) -> String {
    let mut out = String::new();
    let mut w = 0;
    for c in text.chars() {
        let cw = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
        if w + cw > max {
            break;
        }
        w += cw;
        out.push(if c == '\t' { ' ' } else { c });
    }
    out
}

/// Text from a file or its name as it is shown: characters that have no
/// width or turn the writing around are written out. With them, code can
/// read otherwise than it runs.
pub(crate) fn plain(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\t' => out.push_str("    "),
            '\u{ad}'
            | '\u{61c}'
            | '\u{115f}'
            | '\u{1160}'
            | '\u{180e}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{3164}'
            | '\u{feff}'
            | '\u{ffa0}'
            | '\u{e0000}'..='\u{e0fff}' => out.push_str(&format!("<U+{:04X}>", u32::from(c))),
            // A line that ends in CR LF.
            '\r' => out.push_str("<CR>"),
            c if c.is_control() => out.push_str(&format!("<U+{:04X}>", u32::from(c))),
            c => out.push(c),
        }
    }
    out
}

pub(crate) fn plural(n: usize, one: &str) -> String {
    format!("{n} {one}{}", if n == 1 { "" } else { "s" })
}

/// A diff's line as it is drawn, with its numbers.
pub(crate) fn diff_row(l: &DiffLine, c: &ThemeColors) -> (String, Style) {
    let num = |n: Option<u32>| n.map_or_else(|| "    ".to_owned(), |n| format!("{n:>4}"));
    let numbered = |mark: char| {
        let text = plain(&l.text);
        format!("{} {} {mark} {text}", num(l.old), num(l.new))
    };
    match l.kind {
        LineKind::Header | LineKind::Note => (l.text.clone(), Style::new().fg(c.muted)),
        LineKind::Hunk => (l.text.clone(), Style::new().fg(c.accent)),
        LineKind::Add => (numbered('+'), Style::new().fg(Color::Indexed(2))),
        LineKind::Del => (numbered('-'), Style::new().fg(c.error)),
        LineKind::Context => (numbered(' '), Style::new().fg(c.fg)),
    }
}

/// How long after a look that took `took` the next one is.
fn pace(took: Duration) -> Duration {
    (took * REST).clamp(REFRESH, LONGEST)
}

impl ReviewApp {
    /// The review of a worktree TermOS made, against its base when `since`
    /// says nothing else.
    pub fn open(wt: Worktree, since: Option<Since>, state_dir: &Path) -> Self {
        let since = since.unwrap_or_else(|| wt.since());
        Self::live(Subject::Worktree(Box::new(wt)), since, state_dir)
    }

    /// The review of the user's own checkout, against the last commit.
    pub fn open_own(own: Own, since: Option<Since>, state_dir: &Path) -> Self {
        let since = since.unwrap_or(Since::LastCommit);
        Self::live(Subject::Own(own), since, state_dir)
    }

    fn live(subject: Subject, since: Since, state_dir: &Path) -> Self {
        let marks = Marks::load(state_dir, subject.checkout().path());
        let source = Arc::new(Live::new(subject.clone(), state_dir));
        Self::with(subject, since, marks, source, false)
    }

    /// Over `source`; `inline` does the work at once (tests).
    fn with(
        subject: Subject,
        since: Since,
        marks: Marks,
        source: Arc<dyn Source>,
        inline: bool,
    ) -> Self {
        // Back to what it was opened with; a worktree's own base else.
        let other = match &since {
            Since::LastCommit | Since::LastTurn => subject.worktree().map(Worktree::since),
            s => Some(s.clone()),
        };
        let mut app = Self {
            subject,
            since,
            other,
            source,
            changes: None,
            trouble: None,
            rows: Vec::new(),
            selected: 0,
            file_top: 0,
            by_path: false,
            unfolded: false,
            ranks: HashMap::new(),
            marks,
            prints: HashMap::new(),
            checks: Checked::default(),
            output: false,
            has_turn: false,
            said: Vec::new(),
            unnamed: HashSet::new(),
            diff: None,
            loading: false,
            failed: 0,
            looking: false,
            again: false,
            cursor: 0,
            diff_top: 0,
            focus: Focus::Files,
            comments: Vec::new(),
            typing: None,
            message: None,
            closing: false,
            inbox: Arc::new(Mutex::new(Vec::new())),
            waker: Arc::new(Mutex::new(None)),
            pending: 0,
            inline,
            next_look: None,
            button_spans: Vec::new(),
            body: (0, 0),
            files_width: 0,
        };
        app.look(false);
        app
    }

    fn run(&mut self, work: impl FnOnce() -> Done + Send + 'static) {
        self.pending += 1;
        if self.inline {
            let d = work();
            self.apply(d);
            return;
        }
        let inbox = Arc::clone(&self.inbox);
        let waker = Arc::clone(&self.waker);
        std::thread::spawn(move || {
            let d = work();
            if let Ok(mut q) = inbox.lock() {
                q.push(d);
            }
            if let Some(w) = waker.lock().ok().and_then(|w| w.clone()) {
                w.wake();
            }
        });
    }

    /// The name marks are kept under for what it is compared with.
    fn against(&self) -> &str {
        match &self.since {
            Since::LastCommit => "",
            Since::Branch(b) | Since::Base { branch: b, .. } => b,
            // The next turn begins somewhere else.
            Since::LastTurn => match &self.changes {
                Some(Ok(c)) => &c.merge_base,
                _ => "turn",
            },
        }
    }

    /// Lists the changes again; `fresh`: with the order worked out anew.
    fn look(&mut self, fresh: bool) {
        let source = Arc::clone(&self.source);
        let since = self.since.clone();
        let known: HashSet<String> = if fresh {
            HashSet::new()
        } else {
            self.ranks.keys().cloned().collect()
        };
        let against = self.against().to_owned();
        let marks = self.marks.clone();
        let stamps: HashMap<String, u64> = self
            .prints
            .iter()
            .map(|(p, (s, _))| (p.clone(), *s))
            .collect();
        self.next_look = Some(Instant::now() + REFRESH);
        self.looking = true;
        self.run(move || {
            let start = Instant::now();
            let changes = source.changes(&since);
            // Only now is it known where the last turn began.
            let against = match (&since, &changes) {
                (Since::LastTurn, Ok(c)) => c.merge_base.clone(),
                _ => against,
            };
            let files: &[Change] = changes.as_ref().map_or(&[], |c| &c.files);
            let asked: Vec<&str> = files
                .iter()
                .map(|f| f.path.as_str())
                .filter(|p| !known.contains(*p))
                .collect();
            // What is generated is not for a change to say.
            let rules_changed = files
                .iter()
                .any(|f| f.path.rsplit('/').next() == Some(".gitattributes"));
            let generated = if rules_changed {
                Vec::new()
            } else {
                source.generated(&asked)
            };
            let prints = files
                .iter()
                .filter(|f| marks.get(&against, &f.path).is_some())
                .filter(|f| stamps.get(&f.path) != Some(&f.stamp))
                .map(|f| (f.path.clone(), f.stamp, source.print(f)))
                .collect();
            let asked = asked.into_iter().map(str::to_owned).collect();
            let checks = source.checks();
            let has_turn = source.has_turn();
            let look = Look {
                asked,
                generated,
                prints,
                changes,
                checks,
                has_turn,
                took: start.elapsed(),
            };
            Done::Look(since, Box::new(look))
        });
    }

    fn files(&self) -> &[Change] {
        match &self.changes {
            Some(Ok(c)) => &c.files,
            _ => &[],
        }
    }

    fn kind(&self, f: &Change) -> Kind {
        self.ranks.get(&f.path).map_or(Kind::Code, |(k, _)| *k)
    }

    /// The selected file.
    fn file(&self) -> Option<&Change> {
        match self.rows.get(self.selected)? {
            Row::File(i) => self.files().get(*i),
            Row::Fold => None,
        }
    }

    /// Whether `f` was marked read as it is now.
    fn is_read(&self, f: &Change) -> bool {
        let Some(mark) = self.marks.get(self.against(), &f.path) else {
            return false;
        };
        self.prints
            .get(&f.path)
            .is_some_and(|(s, p)| *s == f.stamp && p.as_deref() == Some(mark))
    }

    /// Puts the files in order, the same one selected when it is still
    /// there.
    fn arrange(&mut self) {
        let was = self.rows.get(self.selected).copied();
        let was_path = self.file().map(|f| f.path.clone());
        self.arrange_with(was, was_path.clone());
        // Another one took its place.
        let now = self.rows.get(self.selected).copied();
        let fold = |r: Option<Row>| r == Some(Row::Fold);
        if self.file().map(|f| f.path.clone()) != was_path || fold(was) != fold(now) {
            self.diff = None;
            self.load_diff();
        }
    }

    fn arrange_with(&mut self, was: Option<Row>, was_path: Option<String>) {
        let mut order: Vec<usize> = (0..self.files().len()).collect();
        if self.by_path {
            self.rows = order.into_iter().map(Row::File).collect();
        } else {
            let files = self.files();
            order.sort_by_key(|i| {
                let f = &files[*i];
                let (kind, size) = self.ranks.get(&f.path).copied().unwrap_or((Kind::Code, 0));
                (kind, std::cmp::Reverse(size), f.path.clone())
            });
            let made = order
                .iter()
                .position(|i| self.kind(&files[*i]) == Kind::Made)
                .unwrap_or(order.len());
            let folded = order.split_off(made);
            let mut rows: Vec<Row> = order.into_iter().map(Row::File).collect();
            if !folded.is_empty() {
                rows.push(Row::Fold);
                if self.unfolded {
                    rows.extend(folded.into_iter().map(Row::File));
                }
            }
            self.rows = rows;
        }
        let same = match (was, was_path) {
            (_, Some(p)) => self
                .rows
                .iter()
                .position(|r| matches!(r, Row::File(i) if self.files()[*i].path == p)),
            (Some(Row::Fold), _) => self.rows.iter().position(|r| *r == Row::Fold),
            _ => None,
        };
        self.selected = same
            .unwrap_or(self.selected)
            .min(self.rows.len().saturating_sub(1));
    }

    /// The files the agent's last message does not name.
    fn check_names(&mut self) {
        if self.said.is_empty() {
            self.unnamed.clear();
            return;
        }
        let named = |f: &Change| self.said.iter().any(|s| order::mentions(&s.text, &f.path));
        self.unnamed = self
            .files()
            .iter()
            .filter(|f| self.kind(f) != Kind::Made && !named(f))
            .map(|f| f.path.clone())
            .collect();
    }

    fn load_diff(&mut self) {
        if self.output {
            return;
        }
        if self.rows.get(self.selected) == Some(&Row::Fold) {
            self.diff = Some(self.folded());
            self.cursor = 0;
            self.diff_top = 0;
            return;
        }
        let Some(change) = self.file().cloned() else {
            self.diff = None;
            return;
        };
        let start = match &self.changes {
            Some(Ok(c)) => c.merge_base.clone(),
            _ => return,
        };
        if self.loading {
            return;
        }
        self.loading = true;
        let since = self.since.clone();
        let source = Arc::clone(&self.source);
        self.run(move || {
            let before = source.print(&change);
            let lines = source.diff(&change, &start);
            // It changed meanwhile: that is not what is shown.
            let print = before.filter(|b| source.print(&change).as_ref() == Some(b));
            Done::Diff(
                since,
                Shown {
                    stamp: change.stamp,
                    path: change.path,
                    lines,
                    print,
                },
            )
        });
    }

    /// The files behind the fold, in place of a diff.
    fn folded(&self) -> Shown {
        let note = |text: String| DiffLine {
            kind: LineKind::Note,
            text,
            old: None,
            new: None,
        };
        let mut lines = vec![note("Enter lists them. They are:".into())];
        lines.extend(
            self.files()
                .iter()
                .filter(|f| self.kind(f) == Kind::Made)
                .map(|f| note(format!("  {} {}  {}", f.status, plain(&f.path), counts(f)))),
        );
        Shown {
            path: String::new(),
            lines: Ok(lines),
            print: None,
            stamp: 0,
        }
    }

    fn apply(&mut self, done: Done) {
        self.pending = self.pending.saturating_sub(1);
        match done {
            Done::Look(since, look) if since == self.since => {
                self.looking = false;
                self.apply_look(*look);
                if std::mem::take(&mut self.again) {
                    self.look(true);
                }
            }
            Done::Diff(since, d) => {
                self.loading = false;
                let wanted = self.file().map(|f| (f.path.clone(), f.stamp));
                // What the checks printed stands in its place: it is read
                // when that goes.
                if self.output {
                    return;
                }
                let here = wanted.as_ref().is_some_and(|(p, _)| *p == d.path);
                let stamp = d.stamp;
                if here && since == self.since {
                    let changed = self.diff.as_ref().is_none_or(|s| s.path != d.path);
                    if changed {
                        self.cursor = 0;
                        self.diff_top = 0;
                    } else if let Ok(new) = &d.lines {
                        // An agent wrote above it: the line stays where the
                        // eye and the cursor are.
                        let to = same_line(self.diff_lines(), self.cursor, new);
                        self.diff_top = (self.diff_top + to).saturating_sub(self.cursor);
                        self.cursor = to;
                    }
                    self.failed = match &d.lines {
                        Err(_) if !changed => self.failed.saturating_add(1),
                        Err(_) => 1,
                        Ok(_) => 0,
                    };
                    self.diff = Some(d);
                    let n = self.diff_lines().len();
                    self.cursor = self.cursor.min(n.saturating_sub(1));
                    if wanted.is_none_or(|(_, s)| s == stamp) {
                        return;
                    }
                }
                // Another file was selected meanwhile, or this one changed.
                if self.rows.get(self.selected) != Some(&Row::Fold) {
                    self.load_diff();
                }
            }
            // For a comparison left behind.
            Done::Look(..) => {}
            Done::Base(Some(b)) => {
                let since = Since::Branch(b);
                self.other = Some(since.clone());
                self.compare_with(since);
            }
            Done::Base(None) if self.has_turn => self.compare_with(Since::LastTurn),
            Done::Base(None) => {
                self.message = Some(
                    "There is no other branch to compare with; `review.since BRANCH` names one"
                        .into(),
                );
            }
        }
    }

    fn apply_look(&mut self, look: Look) {
        self.next_look = Some(Instant::now() + pace(look.took));
        self.take_look(look);
        // It may be another output, and the file whose diff it stands for be
        // gone.
        if self.output {
            self.show_output();
        }
    }

    fn take_look(&mut self, look: Look) {
        let was = self.rows.get(self.selected).copied();
        let before = self.file().map(|f| (f.path.clone(), f.stamp));
        let made_before = self.made();
        self.checks = look.checks;
        self.has_turn = look.has_turn;
        // A file that an agent is just writing can fail a look: what is
        // shown stays, with the reason.
        if let (Err(e), Some(Ok(_))) = (&look.changes, &self.changes) {
            self.trouble = Some(e.clone());
            return;
        }
        self.trouble = None;
        self.changes = Some(look.changes);
        let sizes: Vec<(String, u32)> = self
            .files()
            .iter()
            .filter(|f| look.asked.contains(&f.path))
            .map(|f| {
                let size = f.added.unwrap_or(0).saturating_add(f.removed.unwrap_or(0));
                (f.path.clone(), size)
            })
            .collect();
        for (path, size) in sizes {
            let kind = order::kind(&path, look.generated.contains(&path));
            self.ranks.insert(path, (kind, size));
        }
        for (path, stamp, print) in look.prints {
            self.prints.insert(path, (stamp, print));
        }
        self.arrange_with(was, before.as_ref().map(|(p, _)| p.clone()));
        self.check_names();
        let now = self.file().map(|f| (f.path.clone(), f.stamp));
        let fold = self.rows.get(self.selected) == Some(&Row::Fold);
        let again = match &self.diff {
            Some(d) => d.lines.is_err() && self.failed < 2,
            None => true,
        };
        if again || now != before || (fold && self.made() != made_before) {
            if now.as_ref().map(|n| &n.0) != before.as_ref().map(|b| &b.0) {
                self.diff = None;
            }
            self.load_diff();
        }
    }

    /// Lock and generated files: how many, the lines added and removed.
    fn made(&self) -> (usize, u32, u32) {
        self.files()
            .iter()
            .filter(|f| self.kind(f) == Kind::Made)
            .fold((0, 0, 0), |(n, a, r), f| {
                (
                    n + 1,
                    a.saturating_add(f.added.unwrap_or(0)),
                    r.saturating_add(f.removed.unwrap_or(0)),
                )
            })
    }

    fn compare_with(&mut self, since: Since) {
        self.since = since;
        self.changes = None;
        self.trouble = None;
        self.rows.clear();
        self.ranks.clear();
        self.prints.clear();
        self.unnamed.clear();
        self.diff = None;
        self.selected = 0;
        self.file_top = 0;
        self.look(false);
    }

    /// The checks' line, and whether it is about a failure. `None` when they
    /// never ran here, and nobody asked for them.
    fn checks_line(&self) -> Option<(String, bool)> {
        let when = |ms: i64| crate::turns_app::when(ms);
        let r = match (&self.checks.record, self.checks.running) {
            (_, Some(since)) => {
                return Some((format!("◐ checks run here since {}", when(since)), false));
            }
            (None, _) => return Some(("○ checks: never run here (x runs them)".into(), false)),
            (Some(r), _) => r,
        };
        let mut says = check_words::summary(&r.steps);
        for m in check_words::remarks(r) {
            says.push_str(&format!(" · {m}"));
        }
        let says = plain(&says);
        let standing = check_words::stands(r);
        let failed = standing == Standing::Failed;
        Some(if self.checks.current {
            let mark = match standing {
                Standing::Passed => "✓",
                Standing::Failed => "✗",
                Standing::Unknown => "○",
            };
            let how = if failed {
                " · l output · f to the agent"
            } else {
                ""
            };
            (
                format!("{mark} checks: {says} · {}{how}", when(r.at)),
                failed,
            )
        } else {
            (
                format!(
                    "○ checks: out of date, the code changed since {} (then: {says}) · x runs them",
                    when(r.at)
                ),
                false,
            )
        })
    }

    /// The failures of the code that is here, without those a comparison
    /// found in the code before the work.
    fn failures(&self) -> Vec<Failure<'_>> {
        let Some(r) = self.checks.record.as_ref().filter(|_| self.checks.current) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for done in r.steps.iter().filter(|d| d.outcome != Outcome::Passed) {
            let (new, before, compared) = match r.compared(done) {
                Some(c) if c.old => continue,
                Some(c) => (c.new.as_slice(), c.before.as_slice(), true),
                None if done.outcome == Outcome::Failed => {
                    (done.failing.as_slice(), &[][..], false)
                }
                None => continue,
            };
            out.push(Failure {
                done,
                new,
                before,
                compared,
            });
        }
        out
    }

    /// The end of what the checks printed, in place of a diff.
    fn show_output(&mut self) {
        let Some(r) = &self.checks.record else {
            self.output = false;
            self.load_diff();
            return;
        };
        let line = |kind: LineKind, text: String| DiffLine {
            kind,
            text,
            old: None,
            new: None,
        };
        let mut lines = Vec::new();
        for d in &r.steps {
            lines.push(line(
                LineKind::Hunk,
                format!(
                    "{}: `{}` {}",
                    plain(&d.label()),
                    plain(&d.command),
                    plain(&check_words::how(d))
                ),
            ));
            if d.outcome != Outcome::Passed {
                lines.extend(d.tail.iter().map(|l| line(LineKind::Note, plain(l))));
                if let Some(run) = &d.log {
                    lines.push(line(LineKind::Note, format!("(whole output: run {run})")));
                }
            }
        }
        self.diff = Some(Shown {
            path: String::new(),
            lines: Ok(lines),
            print: None,
            stamp: 0,
        });
        self.cursor = self.cursor.min(self.diff_lines().len().saturating_sub(1));
    }

    fn toggle_output(&mut self) -> AppEffect {
        if self.checks.record.is_none() {
            self.message = Some("The checks have not run here: x runs them".into());
            return AppEffect::Redraw;
        }
        self.output = !self.output;
        self.cursor = 0;
        self.diff_top = 0;
        if self.output {
            self.focus = Focus::Diff;
            self.show_output();
        } else {
            self.diff = None;
            self.load_diff();
        }
        AppEffect::Redraw
    }

    /// `f`: what failed goes to the agent, with the comments.
    fn send_failures(&mut self) -> AppEffect {
        if self.failures().is_empty() {
            self.message = Some(
                match (&self.checks.record, self.checks.current) {
                    (None, _) => "The checks have not run here: x runs them",
                    (Some(_), false) => "The checks ran on other code: x runs them again",
                    (Some(r), true) if check_words::stands(r) == Standing::Failed => {
                        "What fails here failed before this work too"
                    }
                    (Some(_), true) => "No check failed",
                }
                .into(),
            );
            return AppEffect::Redraw;
        }
        let mut text = check_words::for_agent(&self.failures());
        if !self.comments.is_empty() {
            text = format!("{}\n\n{text}", self.message_for_agent());
        }
        self.tell_agent(text)
    }

    /// They stay here until they are on their way.
    fn tell_agent(&self, text: String) -> AppEffect {
        AppEffect::TellAgent {
            worktree: self.subject.worktree().map(|w| w.name.clone()),
            dir: self.subject.checkout().path().to_owned(),
            text,
        }
    }

    /// What `b` compares with next: the last commit, the base or a branch,
    /// where the last turn began.
    fn next_since(&self) -> Option<Since> {
        match &self.since {
            Since::LastCommit => self.other.clone(),
            Since::Branch(_) | Since::Base { .. } if self.has_turn => Some(Since::LastTurn),
            _ => Some(Since::LastCommit),
        }
    }

    /// `b`: another start to compare with.
    fn switch_base(&mut self) -> AppEffect {
        if let Some(next) = self.next_since() {
            self.compare_with(next);
        } else {
            let source = Arc::clone(&self.source);
            let branch = match &self.changes {
                Some(Ok(c)) => c.branch.clone(),
                _ => None,
            };
            self.run(move || Done::Base(source.base(branch.as_deref())));
        }
        AppEffect::Redraw
    }

    fn diff_lines(&self) -> &[DiffLine] {
        match &self.diff {
            Some(Shown { lines: Ok(l), .. }) => l,
            _ => &[],
        }
    }

    /// The comment being typed is done.
    fn add_comment(&mut self) {
        if let Some(mut c) = self.typing.take() {
            c.text = c.text.trim().to_owned();
            if !c.text.is_empty() {
                self.comments.push(c);
            }
        }
    }

    /// The diff's lines when they are the selected file's.
    fn lines_here(&self) -> &[DiffLine] {
        let path = self.file().map(|f| f.path.as_str());
        match &self.diff {
            Some(d) if Some(d.path.as_str()) == path => self.diff_lines(),
            _ => &[],
        }
    }

    fn select_row(&mut self, i: usize) -> AppEffect {
        let n = self.rows.len();
        if n == 0 {
            return AppEffect::None;
        }
        let i = i.min(n - 1);
        if i != self.selected || self.diff.is_none() || self.output {
            self.output = false;
            self.selected = i;
            self.diff = None;
            self.load_diff();
        }
        AppEffect::Redraw
    }

    fn toggle_fold(&mut self) -> AppEffect {
        self.unfolded = !self.unfolded;
        self.arrange();
        AppEffect::Redraw
    }

    fn move_cursor(&mut self, to: usize) -> AppEffect {
        let n = self.diff_lines().len();
        if n == 0 {
            return AppEffect::None;
        }
        self.cursor = to.min(n - 1);
        AppEffect::Redraw
    }

    /// `v`: marks the file read as it is shown and goes to the next one not
    /// read, or takes the mark away.
    fn toggle_read(&mut self) -> AppEffect {
        let Some(f) = self.file().cloned() else {
            return AppEffect::None;
        };
        let top = self.subject.checkout().path().to_owned();
        let against = self.against().to_owned();
        if self.is_read(&f) {
            let saved = self.marks.set(&top, &against, &f.path, None);
            self.say_if_not_saved(saved);
            return AppEffect::Redraw;
        }
        // Of the version that is on screen.
        let shown = self
            .diff
            .as_ref()
            .filter(|d| d.path == f.path && d.stamp == f.stamp);
        let Some(print) = shown.and_then(|d| d.print.clone()) else {
            self.message = Some(
                match shown {
                    None => "It changed: look at it again first",
                    Some(_) => "It cannot be marked: it is changing, or not a plain file",
                }
                .into(),
            );
            return AppEffect::Redraw;
        };
        self.prints
            .insert(f.path.clone(), (f.stamp, Some(print.clone())));
        let saved = self.marks.set(&top, &against, &f.path, Some(print));
        self.say_if_not_saved(saved);
        let n = self.rows.len();
        let next = (1..n)
            .map(|d| (self.selected + d) % n)
            .find(|i| match self.rows[*i] {
                Row::File(f) => !self.is_read(&self.files()[f]),
                Row::Fold => false,
            });
        match next {
            Some(i) => self.select_row(i),
            None => {
                self.message = Some(match self.made().0 {
                    n if n > 0 && !self.unfolded && !self.by_path => {
                        "All read, but for the lock and generated files".into()
                    }
                    _ => "All read".into(),
                });
                AppEffect::Redraw
            }
        }
    }

    fn say_if_not_saved(&mut self, saved: std::io::Result<()>) {
        if let Err(e) = saved {
            self.message = Some(format!("The mark is for this window only: {e}"));
        }
    }

    /// The line of the new file at the cursor; on the file list its first
    /// change.
    fn line_here(&self) -> Option<u32> {
        let lines = self.lines_here();
        let from = match self.focus {
            Focus::Diff => self.cursor,
            Focus::Files => lines
                .iter()
                .position(|l| matches!(l.kind, LineKind::Add | LineKind::Del))?,
        };
        // A removed line: what is there now.
        let next = lines.get(from..)?.iter().find_map(|l| l.new);
        next.or_else(|| lines[..from].iter().rev().find_map(|l| l.new))
    }

    /// `e`: the file in the user's editor, at the line.
    fn edit(&mut self) -> AppEffect {
        let Some(f) = self.file() else {
            return AppEffect::None;
        };
        let path = self.subject.checkout().path().join(&f.path);
        let shown = path.display().to_string();
        let why = if f.status == 'D' {
            "It is deleted: there is nothing to open"
        } else if f.path.contains(char::is_control)
            || f.path.contains(char::REPLACEMENT_CHARACTER)
            || shown.trim() != shown
        {
            "Its name cannot be passed on: open it from a shell"
        } else {
            return AppEffect::Command(match self.line_here() {
                Some(l) => format!("file.edit {shown}:{l}"),
                None => format!("file.edit {shown}"),
            });
        };
        self.message = Some(why.into());
        AppEffect::Redraw
    }

    /// Where the cursor's line is, for a comment.
    fn here(&self) -> Option<Comment> {
        let f = self.file()?;
        if self.focus == Focus::Files {
            return Some(Comment {
                path: f.path.clone(),
                at: String::new(),
                quote: String::new(),
                text: String::new(),
            });
        }
        let l = self.lines_here().get(self.cursor)?;
        let at = match (l.kind, l.old, l.new) {
            (LineKind::Del, Some(o), _) => format!("removed line {o}"),
            (_, _, Some(n)) => format!("line {n}"),
            _ => String::new(),
        };
        let quote = match l.kind {
            LineKind::Add | LineKind::Del | LineKind::Context => l.text.trim().to_owned(),
            _ => String::new(),
        };
        Some(Comment {
            path: f.path.clone(),
            at,
            quote,
            text: String::new(),
        })
    }

    /// The comments as one message for the agent.
    pub fn message_for_agent(&self) -> String {
        self.message_with(&self.comments)
    }

    fn message_with(&self, comments: &[Comment]) -> String {
        let branch = match (&self.subject, &self.changes) {
            (Subject::Worktree(w), _) => format!("this worktree (branch {})", w.branch),
            (
                Subject::Own(_),
                Some(Ok(Changes {
                    branch: Some(b), ..
                })),
            ) => {
                format!("this folder (branch {b})")
            }
            _ => "this folder".to_owned(),
        };
        let mut m = format!("Review comments on your changes in {branch}:\n\n");
        for c in comments {
            let mut place = c.path.clone();
            if !c.at.is_empty() {
                place.push_str(&format!(", {}", c.at));
            }
            if !c.quote.is_empty() {
                place.push_str(&format!(" (`{}`)", fit(&c.quote, 80)));
            }
            m.push_str(&format!("- {place}: {}\n", c.text));
        }
        m.push_str("\nPlease address them, then say what you changed.");
        m
    }

    pub fn comments(&self) -> &[Comment] {
        &self.comments
    }

    /// The buttons along the top.
    fn buttons(&self) -> Vec<Button> {
        let send = match self.comments.len() {
            0 => "Send to agent".to_owned(),
            n => format!("Send to agent ({n})"),
        };
        let mut v = vec![
            (send, 's'),
            ("Check".to_owned(), 'x'),
            ("Commit".to_owned(), 'C'),
        ];
        if self.subject.worktree().is_some() {
            v.extend(
                [
                    ("Merge", 'm'),
                    ("Pull request", 'p'),
                    ("Archive", 'a'),
                    ("Discard", 'd'),
                    ("Open", 'o'),
                ]
                .map(|(l, k)| (l.to_owned(), k)),
            );
        }
        v.push((
            match self.next_since() {
                Some(Since::Branch(b) | Since::Base { branch: b, .. }) => format!("Since {b}"),
                Some(Since::LastTurn) => "Since the last turn".to_owned(),
                Some(Since::LastCommit) => "Since the last commit".to_owned(),
                None => "Since a branch".to_owned(),
            },
            'b',
        ));
        v
    }

    fn action(&mut self, key: char) -> AppEffect {
        let verb = match key {
            's' => {
                if self.comments.is_empty() {
                    self.message = Some("No comments yet: c on a line adds one".into());
                    return AppEffect::Redraw;
                }
                return self.tell_agent(self.message_for_agent());
            }
            'f' => return self.send_failures(),
            'l' => return self.toggle_output(),
            'x' => {
                let top = self.subject.checkout().path().display();
                return AppEffect::Command(format!("review.check {top}"));
            }
            'U' => {
                let top = self.subject.checkout().path().display();
                return AppEffect::Command(format!("undo.open {top}"));
            }
            'b' => return self.switch_base(),
            'e' => return self.edit(),
            'v' => return self.toggle_read(),
            't' => {
                self.by_path = !self.by_path;
                self.arrange();
                return AppEffect::Redraw;
            }
            'C' => "commit",
            'm' => "merge",
            'p' => "pr",
            'a' => "archive",
            'd' => "discard",
            'o' => "open",
            _ => return AppEffect::None,
        };
        AppEffect::Command(match (&self.subject, verb) {
            // By its folder: another repository's can have the same name.
            (Subject::Worktree(w), v) => format!("worktree.at {v} {}", w.path.display()),
            (Subject::Own(o), "commit") => format!("review.commit {}", o.path().display()),
            // The rest is for worktrees.
            (Subject::Own(_), _) => return AppEffect::None,
        })
    }

    /// `claude's turn of 14:32`.
    fn turn_words(&self) -> String {
        match &self.changes {
            Some(Ok(Changes {
                turn: Some((who, at)),
                ..
            })) => format!("{who}'s turn of {}", crate::turns_app::when(*at)),
            _ => "the last turn".to_owned(),
        }
    }

    /// The checkout and what it is compared with.
    fn head(&self) -> String {
        match &self.subject {
            Subject::Worktree(w) => {
                let mut head = format!("{}  {}", w.name, w.branch);
                match &self.since {
                    Since::LastCommit => head.push_str(", since the last commit"),
                    Since::Branch(b) => head.push_str(&format!(", since {b}")),
                    Since::Base { branch, .. } => head.push_str(&format!(" → {branch}")),
                    Since::LastTurn => head.push_str(&format!(", since {}", self.turn_words())),
                }
                if w.ports.is_some() {
                    head.push_str(&format!("  ports {}", w.ports_text()));
                }
                head
            }
            Subject::Own(o) => {
                let on = match &self.changes {
                    Some(Ok(Changes {
                        branch: Some(b), ..
                    })) => format!("  {b}"),
                    Some(Ok(_)) => "  on no branch".to_owned(),
                    _ => String::new(),
                };
                let since = match &self.since {
                    Since::LastCommit => "the last commit".to_owned(),
                    Since::Branch(b) | Since::Base { branch: b, .. } => b.clone(),
                    Since::LastTurn => self.turn_words(),
                };
                format!("{}{on}, since {since}", o.label())
            }
        }
    }

    fn summary(&self) -> String {
        let c = match &self.changes {
            None => return "looking…".to_owned(),
            Some(Err(e)) => return e.clone(),
            Some(Ok(c)) => c,
        };
        let mut parts = Vec::new();
        if !matches!(self.since, Since::LastCommit | Since::LastTurn) {
            parts.push(plural(c.ahead as usize, "commit"));
            if c.uncommitted {
                parts.push("changes not committed".into());
            }
            if c.behind > 0 {
                parts.push(format!("{} behind", c.behind));
            }
        }
        if let Some(e) = &self.trouble {
            parts.insert(0, format!("not up to date ({e})"));
        }
        parts.push(match &c.uncounted {
            None => format!("+{} -{}", c.added(), c.removed()),
            Some(e) => format!("lines not counted ({e})"),
        });
        let hidden = c.files.iter().filter(|f| f.hidden).count();
        if hidden > 0 {
            parts.push(format!("{hidden} git was told to ignore"));
        }
        let read = c.files.iter().filter(|f| self.is_read(f)).count();
        if read > 0 {
            parts.push(format!("{read} of {} read", c.files.len()));
        }
        if c.left_out > 0 {
            parts.push(format!("{} more files not listed", c.left_out));
        }
        match c.not_compared.as_slice() {
            [] => {}
            [one] => parts.push(format!("not compared: {}", plain(one))),
            [one, more @ ..] => {
                parts.push(format!(
                    "not compared: {} and {} more",
                    plain(one),
                    more.len()
                ));
            }
        }
        if c.submodules {
            parts.push("not in its submodules".into());
        }
        if c.filters_aside {
            parts.push("without this repository's own filters".into());
        }
        parts.join(", ")
    }

    /// A row of the list, `w` columns wide, and whether it is a quiet one.
    /// Its mark: `✓` read, `!` not named by the agent.
    fn row_text(&self, row: Row, w: usize) -> (String, bool) {
        let f = match row {
            Row::File(i) => match self.files().get(i) {
                Some(f) => f,
                None => return (String::new(), true),
            },
            Row::Fold => {
                let (n, a, r) = self.made();
                let mark = if self.unfolded { '▾' } else { '▸' };
                return (format!("{mark} {n} lock and generated  +{a} -{r}"), true);
            }
        };
        let read = self.is_read(f);
        let mark = match (read, self.unnamed.contains(&f.path)) {
            (true, _) => '✓',
            (false, true) => '!',
            _ => ' ',
        };
        let n = counts(f);
        let name_w = w.saturating_sub(5 + n.len());
        let path = plain(&f.path);
        let shown = if UnicodeWidthStr::width(path.as_str()) <= name_w {
            path.as_str()
        } else {
            path.rsplit('/').next().unwrap_or(&path)
        };
        let shown = fit(shown, name_w);
        let gap = name_w - UnicodeWidthStr::width(shown.as_str());
        (
            format!("{mark}{} {shown}{} {n}", f.status, " ".repeat(gap)),
            read,
        )
    }

    /// What the agents' last messages leave out.
    fn unnamed_note(&self) -> Option<String> {
        let mut who: Vec<&str> = self.said.iter().map(|s| s.who.as_str()).collect();
        who.sort_unstable();
        who.dedup();
        let who = match (self.said.len(), who.as_slice()) {
            (1, [one]) => format!("{one}'s last message does"),
            _ => format!("the last messages of {} do", who.join(" and ")),
        };
        let names: Vec<&str> = self
            .rows
            .iter()
            .filter_map(|r| match r {
                Row::File(i) => Some(self.files().get(*i)?.path.as_str()),
                Row::Fold => None,
            })
            .filter(|p| self.unnamed.contains(*p))
            .collect();
        (!names.is_empty()).then(|| {
            format!(
                "{who} not name {} (!): {}",
                plural(names.len(), "file"),
                names.join(", ")
            )
        })
    }
}

/// `+3 -1`, or `bin`.
fn counts(f: &Change) -> String {
    match (f.added, f.removed) {
        (Some(a), Some(r)) => format!("+{a} -{r}"),
        _ => "bin".to_owned(),
    }
}

impl App for ReviewApp {
    fn title(&self) -> String {
        format!("Review: {}", self.subject.checkout().label())
    }

    fn icon(&self) -> termos_render::icons::Icon {
        termos_render::icons::Icon::Git
    }

    fn reopen(&self) -> Option<String> {
        Some(match (&self.subject, &self.since) {
            (s, Since::Branch(b)) => {
                format!("review.since {b} {}", s.checkout().path().display())
            }
            (s, Since::LastTurn) => {
                format!("review.turn {}", s.checkout().path().display())
            }
            // A worktree's folder opens as that.
            (s, _) => format!("review.open {}", s.checkout().path().display()),
        })
    }

    fn reviews(&self) -> Option<PathBuf> {
        Some(self.subject.checkout().path().to_owned())
    }

    fn unsent(&self) -> Option<String> {
        // The one being typed too.
        let typed = self.typing.iter().filter(|c| !c.text.trim().is_empty());
        let all: Vec<Comment> = self.comments.iter().chain(typed).cloned().collect();
        (!all.is_empty()).then(|| self.message_with(&all))
    }

    fn agents_said(&mut self, said: Vec<AgentSaid>) {
        self.said = said;
        self.check_names();
    }

    fn busy(&self) -> bool {
        self.pending > 0
    }

    fn set_waker(&mut self, waker: AppWaker) {
        if let Ok(mut slot) = self.waker.lock() {
            *slot = Some(waker.clone());
        }
        if self.inbox.lock().is_ok_and(|q| !q.is_empty()) {
            waker.wake();
        }
    }

    fn catch_up(&mut self) {
        let done: Vec<Done> = self
            .inbox
            .lock()
            .map(|mut q| std::mem::take(&mut *q))
            .unwrap_or_default();
        for d in done {
            self.apply(d);
        }
    }

    fn deadline(&self) -> Option<Instant> {
        self.next_look
    }

    fn on_timer(&mut self, now: Instant) -> AppEffect {
        if self.next_look.is_some_and(|t| t <= now) {
            if self.pending == 0 {
                self.look(false);
            } else {
                self.next_look = Some(now + REFRESH);
            }
        }
        AppEffect::None
    }

    fn handle_paste(&mut self, text: &str) -> AppEffect {
        if let Some(c) = &mut self.typing {
            c.text.push_str(&text.replace(['\r', '\n'], " "));
            return AppEffect::Redraw;
        }
        AppEffect::None
    }

    fn handle_key(&mut self, key: KeyEvent) -> AppEffect {
        if let Some(c) = &mut self.typing {
            match key.code {
                KeyCode::Esc => self.typing = None,
                KeyCode::Enter => self.add_comment(),
                KeyCode::Backspace => {
                    c.text.pop();
                }
                KeyCode::Char(ch) if !key.mods.contains(Mods::CTRL) => c.text.push(ch),
                _ => return AppEffect::None,
            }
            return AppEffect::Redraw;
        }
        // Ctrl-P is no `p`, which opens a pull request.
        if key.mods.intersects(Mods::CTRL | Mods::ALT) {
            return AppEffect::None;
        }
        let closing = std::mem::take(&mut self.closing);
        let had = self.message.take().is_some();
        let page = usize::from(self.body.1.max(2) - 1);
        let effect = match key.code {
            KeyCode::Esc | KeyCode::Char('q') if !self.comments.is_empty() && !closing => {
                self.closing = true;
                self.message = Some(format!(
                    "{} not sent: q again closes (they go to the clipboard), s sends",
                    plural(self.comments.len(), "comment")
                ));
                AppEffect::Redraw
            }
            KeyCode::Esc | KeyCode::Char('q') => AppEffect::Close,
            KeyCode::Tab | KeyCode::BackTab => {
                self.focus = match self.focus {
                    Focus::Files => Focus::Diff,
                    Focus::Diff => Focus::Files,
                };
                AppEffect::Redraw
            }
            KeyCode::Enter if self.rows.get(self.selected) == Some(&Row::Fold) => {
                self.toggle_fold()
            }
            KeyCode::Right | KeyCode::Enter if self.focus == Focus::Files => {
                self.focus = Focus::Diff;
                AppEffect::Redraw
            }
            KeyCode::Left if self.focus == Focus::Diff => {
                self.focus = Focus::Files;
                AppEffect::Redraw
            }
            KeyCode::Down | KeyCode::Char('j') => match self.focus {
                Focus::Files => self.select_row(self.selected + 1),
                Focus::Diff => self.move_cursor(self.cursor + 1),
            },
            KeyCode::Up | KeyCode::Char('k') => match self.focus {
                Focus::Files => self.select_row(self.selected.saturating_sub(1)),
                Focus::Diff => self.move_cursor(self.cursor.saturating_sub(1)),
            },
            KeyCode::PageDown | KeyCode::Char(' ') => self.move_cursor(self.cursor + page),
            KeyCode::PageUp => self.move_cursor(self.cursor.saturating_sub(page)),
            KeyCode::Char('n') => self.select_row(self.selected + 1),
            KeyCode::Char('N') => self.select_row(self.selected.saturating_sub(1)),
            KeyCode::Char('c') => {
                self.typing = self.here();
                if self.typing.is_some() {
                    AppEffect::Redraw
                } else {
                    AppEffect::None
                }
            }
            KeyCode::Char('u') => {
                if self.comments.pop().is_some() {
                    AppEffect::Redraw
                } else {
                    AppEffect::None
                }
            }
            KeyCode::Char('r') => {
                self.failed = 0;
                if self.looking {
                    self.again = true;
                } else {
                    self.look(true);
                }
                AppEffect::Redraw
            }
            KeyCode::Char(ch) => self.action(ch),
            _ => AppEffect::None,
        };
        match effect {
            AppEffect::None if had => AppEffect::Redraw,
            e => e,
        }
    }

    fn handle_mouse(&mut self, event: MouseEvent) -> AppEffect {
        let (top, height) = self.body;
        match event.kind {
            MouseKind::Down(MouseButton::Left) if event.y == 1 => {
                let hit = self
                    .button_spans
                    .iter()
                    .find(|(x, w, _)| event.x >= *x && event.x < x + w);
                match hit.map(|(_, _, key)| *key) {
                    Some(key) => {
                        // What was typed counts, as with Enter.
                        self.add_comment();
                        self.action(key)
                    }
                    None => AppEffect::None,
                }
            }
            MouseKind::Down(MouseButton::Left) if event.y >= top && event.y < top + height => {
                let row = usize::from(event.y - top);
                if event.x < self.files_width {
                    self.focus = Focus::Files;
                    if self.rows.get(self.file_top + row) == Some(&Row::Fold) {
                        self.select_row(self.file_top + row);
                        return self.toggle_fold();
                    }
                    self.select_row(self.file_top + row)
                } else {
                    self.focus = Focus::Diff;
                    self.move_cursor(self.diff_top + row)
                }
            }
            MouseKind::ScrollDown if event.x >= self.files_width => {
                self.move_cursor(self.cursor + 3)
            }
            MouseKind::ScrollUp if event.x >= self.files_width => {
                self.move_cursor(self.cursor.saturating_sub(3))
            }
            MouseKind::ScrollDown => self.select_row(self.selected + 1),
            MouseKind::ScrollUp => self.select_row(self.selected.saturating_sub(1)),
            _ => AppEffect::None,
        }
    }

    fn render(&mut self, area: TuiRect, buf: &mut Buffer, theme: &Theme) {
        if area.height < 8 || area.width < 30 {
            return;
        }
        let c = &theme.colors;
        let w = usize::from(area.width - 2);
        let put = |buf: &mut Buffer, x: u16, y: u16, text: &str, max: usize, style: Style| {
            buf.set_stringn(x, y, fit(text, max), max, tui_style(style));
        };
        // The checkout and where it stands.
        let head = self.head();
        put(
            buf,
            area.x + 1,
            area.y,
            &head,
            w,
            Style::new().fg(c.fg).attrs(Attrs::BOLD),
        );
        let summary = self.summary();
        let sx = area.x + 1 + width(&fit(&head, w)) + 3;
        if sx < area.right() {
            put(
                buf,
                sx,
                area.y,
                &summary,
                usize::from(area.right() - sx),
                Style::new().fg(c.muted),
            );
        }
        // The buttons.
        self.button_spans.clear();
        let mut x = area.x + 1;
        for (label, key) in self.buttons() {
            let label = format!("[{label}]");
            let bw = width(&label);
            if x + bw > area.right() {
                break;
            }
            put(
                buf,
                x,
                area.y + 1,
                &label,
                usize::from(bw),
                Style::new().fg(c.accent),
            );
            self.button_spans.push((x - area.x, bw, key));
            x += bw + 1;
        }
        if let Some(pr) = self.subject.worktree().and_then(|w| w.pr.as_ref())
            && x + 2 < area.right()
        {
            put(
                buf,
                x + 1,
                area.y + 1,
                pr,
                usize::from(area.right() - x - 1),
                Style::new().fg(c.muted),
            );
        }
        // Files on the left, the diff on the right.
        let top = area.y + 2;
        let checks = self.checks_line();
        let height = area.height - 4 - u16::from(checks.is_some());
        if let Some((line, failed)) = checks {
            let style = Style::new().fg(if failed { c.error } else { c.muted });
            put(buf, area.x + 1, top + height, &line, w, style);
        }
        self.body = (top - area.y, height);
        let files_w = (area.width / 3).clamp(16, 40);
        self.files_width = files_w;
        let rows = usize::from(height);
        if self.selected < self.file_top {
            self.file_top = self.selected;
        } else if self.selected >= self.file_top + rows {
            self.file_top = self.selected + 1 - rows;
        }
        if self.rows.is_empty() {
            let text = match &self.changes {
                Some(Ok(_)) if self.since == Since::LastCommit => "Nothing since the last commit",
                Some(Ok(c)) if !c.not_compared.is_empty() => "Nothing else changed",
                Some(Ok(_)) if self.since == Since::LastTurn => "Nothing since the last turn began",
                Some(Ok(_)) => "No changes yet",
                Some(Err(_)) => "Cannot read it",
                None => "Looking…",
            };
            put(
                buf,
                area.x + 1,
                top,
                text,
                usize::from(files_w - 2),
                Style::new().fg(c.muted),
            );
        }
        let shown: Vec<(usize, Row)> = self
            .rows
            .iter()
            .copied()
            .enumerate()
            .skip(self.file_top)
            .take(rows)
            .collect();
        for (y, (i, row)) in (top..).zip(shown) {
            let (line, quiet) = self.row_text(row, usize::from(files_w));
            let mut style = Style::new().fg(if quiet { c.muted } else { c.fg });
            if i == self.selected {
                style = if self.focus == Focus::Files {
                    c.selected(style)
                } else {
                    style.attrs(Attrs::BOLD)
                };
            }
            put(buf, area.x, y, &line, usize::from(files_w - 1), style);
        }
        for y in top..top + height {
            put(buf, area.x + files_w, y, "│", 1, Style::new().fg(c.border));
        }
        let dx = area.x + files_w + 2;
        let dw = usize::from(area.right().saturating_sub(dx));
        let lines = self.diff_lines().to_vec();
        if self.cursor < self.diff_top {
            self.diff_top = self.cursor;
        } else if self.cursor >= self.diff_top + rows {
            self.diff_top = self.cursor + 1 - rows;
        }
        if let Some(Shown { lines: Err(e), .. }) = &self.diff {
            put(buf, dx, top, e, dw, Style::new().fg(c.error));
        }
        for (row, (i, l)) in lines
            .iter()
            .enumerate()
            .skip(self.diff_top)
            .take(rows)
            .enumerate()
        {
            let y = top + u16::try_from(row).unwrap_or(0);
            let (text, style) = diff_row(l, c);
            let style = if i == self.cursor && self.focus == Focus::Diff {
                style.bg(c.selection_bg)
            } else {
                style
            };
            put(buf, dx, y, &text, dw, style);
        }
        // Comments, or the one being typed; then the keys.
        let cy = area.bottom() - 2;
        if let Some(t) = &self.typing {
            put(
                buf,
                area.x + 1,
                cy,
                &comment_line(t, w),
                w,
                Style::new().fg(c.fg),
            );
        } else if let Some(m) = &self.message {
            put(buf, area.x + 1, cy, m, w, Style::new().fg(c.accent));
        } else if !self.comments.is_empty() {
            let last = self
                .comments
                .last()
                .map_or(String::new(), |l| l.text.clone());
            put(
                buf,
                area.x + 1,
                cy,
                &format!(
                    "{} comment{} for the agent (last: {last}); s sends them, u removes the last",
                    self.comments.len(),
                    if self.comments.len() == 1 { "" } else { "s" }
                ),
                w,
                Style::new().fg(c.fg),
            );
        } else if let Some(note) = self.unnamed_note() {
            put(buf, area.x + 1, cy, &note, w, Style::new().fg(c.muted));
        }
        let keys = if self.typing.is_some() {
            "Enter adds it · Esc cancels"
        } else {
            "↑↓ move · Tab files/diff · v read · c comment · s send · x check · e editor · C commit · b compare · U undo · t order · r refresh · q close"
        };
        put(
            buf,
            area.x + 1,
            area.bottom() - 1,
            keys,
            w,
            Style::new().fg(c.muted),
        );
    }
}

/// Where the line `at` of `old` is in `new`: the same text with the most of
/// the same around it, the nearest of those; else the line that has its
/// number now.
fn same_line(old: &[DiffLine], at: usize, new: &[DiffLine]) -> usize {
    let Some(line) = old.get(at) else {
        return 0;
    };
    let same = |a: Option<&DiffLine>, b: Option<&DiffLine>| match (a, b) {
        (Some(a), Some(b)) => a.kind == b.kind && a.text == b.text,
        _ => false,
    };
    let around = |i: usize| {
        (1..=3)
            .flat_map(|d| {
                [
                    (at.checked_sub(d), i.checked_sub(d)),
                    (Some(at + d), Some(i + d)),
                ]
            })
            .filter(|(a, b)| same(a.and_then(|a| old.get(a)), b.and_then(|b| new.get(b))))
            .count()
    };
    let found = (0..new.len())
        .filter(|i| same(Some(line), new.get(*i)))
        .max_by_key(|i| (around(*i), std::cmp::Reverse(i.abs_diff(at))));
    let numbered = || {
        let n = line.new?;
        new.iter().position(|l| l.new.is_some_and(|m| m >= n))
    };
    found
        .or_else(numbered)
        .unwrap_or(at)
        .min(new.len().saturating_sub(1))
}

/// The line for a comment being typed: its end, where the cursor is, with
/// at most half of the room for what it is about.
fn comment_line(c: &Comment, room: usize) -> String {
    let at = if c.at.is_empty() {
        c.path.clone()
    } else {
        format!("{} {}", c.path, c.at)
    };
    let columns = |s: &str| usize::from(width(s));
    let mut label = format!("Comment on {at}: ");
    if columns(&label) > room / 2 && columns(&label) + columns(&c.text) >= room {
        label = format!(
            "{}: ",
            fit(label.trim_end_matches(": "), (room / 2).max(12))
        );
    }
    let left = room.saturating_sub(columns(&label) + 1);
    let mut text = c.text.as_str();
    if columns(text) > left {
        while columns(text) + 1 > left && !text.is_empty() {
            let mut rest = text.chars();
            rest.next();
            text = rest.as_str();
        }
        return format!("{label}…{text}█");
    }
    format!("{label}{text}█")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::changes::tests::{repo, run, write};
    use crate::worktrees::State;

    /// A checkout made up in memory.
    struct Fixture {
        changes: Mutex<Changes>,
        /// Asked for its base, it says so.
        base: Option<&'static str>,
        generated: Vec<&'static str>,
        /// What it was compared with, each time.
        asked: Mutex<Vec<Since>>,
        checks: Mutex<Checked>,
        turn: bool,
    }

    fn change(path: &str, status: char, added: u32, removed: u32) -> Change {
        Change {
            path: path.into(),
            status,
            added: Some(added),
            removed: Some(removed),
            stamp: 1,
            ..Change::default()
        }
    }

    impl Fixture {
        fn new(files: Vec<Change>) -> Self {
            Self {
                changes: Mutex::new(Changes {
                    files,
                    ahead: 1,
                    uncommitted: true,
                    branch: Some("fix".into()),
                    merge_base: "base".into(),
                    ..Changes::default()
                }),
                base: Some("main"),
                generated: Vec::new(),
                asked: Mutex::new(Vec::new()),
                checks: Mutex::default(),
                turn: false,
            }
        }

        fn edit(&self, f: impl FnOnce(&mut Vec<Change>)) {
            f(&mut self.changes.lock().expect("changes").files);
        }
    }

    impl Source for Fixture {
        fn changes(&self, since: &Since) -> Result<Changes, String> {
            self.asked.lock().expect("asked").push(since.clone());
            Ok(self.changes.lock().expect("changes").clone())
        }
        fn diff(&self, change: &Change, _start: &str) -> Result<Vec<DiffLine>, String> {
            Ok(if change.path == "src/login.rs" {
                changes::parse_diff(
                    "diff --git a/src/login.rs b/src/login.rs\n--- a/src/login.rs\n+++ b/src/login.rs\n@@ -1,3 +1,3 @@\n fn login() {\n-    check(user)\n+    check(user, password)\n }\n",
                )
            } else {
                changes::parse_diff("@@ -0,0 +1,2 @@\n+# Notes\n+todo\n")
            })
        }
        fn print(&self, change: &Change) -> Option<String> {
            Some(format!("{} {}", change.path, change.stamp))
        }
        fn generated(&self, paths: &[&str]) -> Vec<String> {
            paths
                .iter()
                .filter(|p| self.generated.contains(p))
                .map(|p| (*p).to_owned())
                .collect()
        }
        fn base(&self, _branch: Option<&str>) -> Option<String> {
            self.base.map(str::to_owned)
        }
        fn checks(&self) -> Checked {
            self.checks.lock().expect("checks").clone()
        }
        fn has_turn(&self) -> bool {
            self.turn
        }
    }

    fn wt() -> Worktree {
        Worktree {
            name: "fix-login".into(),
            repo: PathBuf::from("/p"),
            path: PathBuf::from("/p-wt/fix-login"),
            branch: "termos/fix-login".into(),
            base: "main".into(),
            base_commit: "abc".into(),
            title: "Fix the login".into(),
            ports: Some((20010, 10)),
            created: 0,
            origin: String::new(),
            state: State::Active,
            head: None,
            pr: None,
            set_up: true,
        }
    }

    fn app() -> ReviewApp {
        let files = vec![
            change("notes.md", '?', 2, 0),
            change("src/login.rs", 'M', 1, 1),
        ];
        let since = wt().since();
        ReviewApp::with(
            Subject::Worktree(Box::new(wt())),
            since,
            Marks::default(),
            Arc::new(Fixture::new(files)),
            true,
        )
    }

    /// The user's own checkout, with files of every kind.
    fn own(source: Fixture) -> (tempfile::TempDir, ReviewApp, Arc<Fixture>) {
        let (dir, own) = repo();
        let source = Arc::new(source);
        let app = ReviewApp::with(
            Subject::Own(own),
            Since::LastCommit,
            Marks::load(&dir.path().join("state"), Path::new("/x")),
            Arc::clone(&source) as Arc<dyn Source>,
            true,
        );
        (dir, app, source)
    }

    fn many() -> Fixture {
        Fixture::new(vec![
            change("Cargo.lock", 'M', 400, 90),
            change("README.md", 'M', 30, 0),
            change("src/big.rs", 'M', 80, 5),
            change("src/login.rs", 'M', 1, 1),
            change("src/schema.rs", 'M', 900, 0),
            change("tests/login.rs", 'A', 200, 0),
        ])
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::plain(code)
    }

    fn press(a: &mut ReviewApp, keys: &str) -> AppEffect {
        let mut last = AppEffect::None;
        for c in keys.chars() {
            last = a.handle_key(key(match c {
                '\n' => KeyCode::Enter,
                '\t' => KeyCode::Tab,
                c => KeyCode::Char(c),
            }));
        }
        last
    }

    /// The names listed, in order.
    fn listed(a: &ReviewApp) -> Vec<String> {
        a.rows
            .iter()
            .map(|r| match r {
                Row::File(i) => a.files()[*i].path.clone(),
                Row::Fold => "(fold)".into(),
            })
            .collect()
    }

    fn render(app: &mut ReviewApp, w: u16, h: u16) -> String {
        let area = TuiRect::new(0, 0, w, h);
        let mut buf = Buffer::empty(area);
        app.render(area, &mut buf, &Theme::default());
        let mut out = String::new();
        for y in 0..h {
            let mut line = String::new();
            let mut skip = 0;
            for x in 0..w {
                if skip > 0 {
                    skip -= 1;
                    continue;
                }
                let sym = buf[(x, y)].symbol();
                skip = UnicodeWidthStr::width(sym).saturating_sub(1);
                line.push_str(sym);
            }
            out.push_str(line.trim_end());
            out.push('\n');
        }
        out
    }

    #[test]
    fn the_review_window_shows_files_and_their_diff() {
        let mut a = app();
        insta::assert_snapshot!("review-window", render(&mut a, 110, 14));
        assert_eq!(
            a.reopen().as_deref(),
            Some("review.open /p-wt/fix-login"),
            "a worktree opens by its folder"
        );
        let (_dir, mut a, _) = own(many());
        press(&mut a, "v");
        a.agents_said(vec![AgentSaid {
            who: "claude".into(),
            text: "I split src/big.rs and fixed login.rs; see README.md.".into(),
        }]);
        insta::assert_snapshot!("review-own", render(&mut a, 110, 14));
    }

    #[test]
    fn comments_go_to_the_agent_and_actions_run_in_windows() {
        let mut a = app();
        // To the diff, down to the changed line, comment on it.
        press(&mut a, "\tjjjjjjc");
        press(&mut a, "also check the password\n");
        assert_eq!(a.comments().len(), 1);
        assert_eq!(a.comments()[0].at, "line 2");
        assert_eq!(a.comments()[0].quote, "check(user, password)");
        // A comment on the other file as a whole.
        press(&mut a, "\tjc");
        a.handle_paste("needs a title");
        press(&mut a, "\n");
        assert!(render(&mut a, 100, 14).contains("[Send to agent (2)]"));
        let msg = a.message_for_agent();
        for part in [
            "in this worktree (branch termos/fix-login):",
            "- src/login.rs, line 2 (`check(user, password)`): also check the password",
            "- notes.md: needs a title",
        ] {
            assert!(msg.contains(part), "{msg}");
        }
        let sent = AppEffect::TellAgent {
            worktree: Some("fix-login".into()),
            dir: PathBuf::from("/p-wt/fix-login"),
            text: msg,
        };
        assert_eq!(press(&mut a, "s"), sent);
        // They stay until the desktop closes the window: it may not find
        // the agent.
        assert_eq!(press(&mut a, "s"), sent);
        press(&mut a, "uu");
        assert_eq!(press(&mut a, "s"), AppEffect::Redraw, "nothing to send");
        for (k, cmd) in [
            ("C", "worktree.at commit /p-wt/fix-login"),
            ("m", "worktree.at merge /p-wt/fix-login"),
            ("p", "worktree.at pr /p-wt/fix-login"),
            ("d", "worktree.at discard /p-wt/fix-login"),
            ("o", "worktree.at open /p-wt/fix-login"),
        ] {
            assert_eq!(press(&mut a, k), AppEffect::Command(cmd.into()));
        }
        // The buttons too.
        render(&mut a, 110, 14);
        let merge = a.button_spans.iter().find(|(_, _, key)| *key == 'm');
        let (x, _, _) = *merge.expect("a button");
        let click = MouseEvent {
            kind: MouseKind::Down(MouseButton::Left),
            x: x + 1,
            y: 1,
            mods: Mods::empty(),
        };
        assert_eq!(
            a.handle_mouse(click),
            AppEffect::Command("worktree.at merge /p-wt/fix-login".into())
        );
        assert_eq!(press(&mut a, "q"), AppEffect::Close);
    }

    /// In the user's own checkout nothing is merged, pushed or thrown away.
    #[test]
    fn an_own_checkout_is_only_committed() {
        let (_dir, mut a, _) = own(many());
        let top = a.reviews().expect("a folder").display().to_string();
        assert_eq!(
            press(&mut a, "C"),
            AppEffect::Command(format!("review.commit {top}"))
        );
        for k in ["m", "p", "a", "d", "o"] {
            assert_eq!(press(&mut a, k), AppEffect::None, "{k}");
        }
        let screen = render(&mut a, 110, 14);
        assert!(!screen.contains("Merge") && !screen.contains("Discard"));
        assert_eq!(
            a.reopen().as_deref(),
            Some(format!("review.open {top}").as_str())
        );
        press(&mut a, "cplease\n");
        assert!(
            a.message_for_agent()
                .contains("in this folder (branch fix):")
        );
        let AppEffect::TellAgent { worktree, dir, .. } = press(&mut a, "s") else {
            panic!("not sent");
        };
        assert_eq!((worktree, dir.display().to_string()), (None, top));
    }

    #[test]
    fn files_come_in_the_order_to_read_them() {
        let mut source = many();
        source.generated = vec!["src/schema.rs"];
        let (_dir, mut a, source) = own(source);
        let first = [
            "src/big.rs",
            "src/login.rs",
            "tests/login.rs",
            "README.md",
            "(fold)",
        ];
        assert_eq!(listed(&a), first);
        // Its size changes while it is read: it stays where it is, and a new
        // one goes where it belongs.
        source.edit(|f| {
            f[3].added = Some(500);
            f[3].stamp = 2;
            f.push(change("src/new.rs", '?', 20, 0));
        });
        a.look(false);
        assert_eq!(
            listed(&a),
            [
                "src/big.rs",
                "src/new.rs",
                "src/login.rs",
                "tests/login.rs",
                "README.md",
                "(fold)"
            ]
        );
        // `r` sorts again.
        press(&mut a, "r");
        assert_eq!(listed(&a)[0], "src/login.rs");
        // The fold opens and closes, by key and mouse.
        a.select_row(5);
        assert!(render(&mut a, 110, 14).contains("▸ 2 lock and generated  +1300 -90"));
        assert!(render(&mut a, 110, 14).contains("M Cargo.lock  +400 -90"));
        press(&mut a, "\n");
        assert_eq!(listed(&a)[5..], ["(fold)", "src/schema.rs", "Cargo.lock"]);
        render(&mut a, 110, 14);
        a.handle_mouse(MouseEvent {
            kind: MouseKind::Down(MouseButton::Left),
            x: 2,
            y: 2 + 5,
            mods: Mods::empty(),
        });
        assert_eq!(listed(&a).len(), 6);
        // By path: everything, in its place.
        a.select_row(0);
        press(&mut a, "t");
        assert_eq!(listed(&a).len(), 7);
        assert_eq!(listed(&a)[0], "Cargo.lock");
        assert_eq!(a.file().expect("a file").path, "src/login.rs");
        press(&mut a, "t");
        assert_eq!(listed(&a).len(), 6);
    }

    /// An agent could hide a file from the review by calling it generated.
    #[test]
    fn a_change_does_not_say_what_is_generated() {
        let mut source = many();
        source.generated = vec!["src/big.rs", "src/schema.rs"];
        source.edit(|f| f.push(change(".gitattributes", 'M', 1, 0)));
        let (_dir, a, _) = own(source);
        assert_eq!(listed(&a)[..2], ["src/schema.rs", "src/big.rs"]);
        assert_eq!(a.made().0, 1, "Cargo.lock is one by its name");
    }

    #[test]
    fn a_file_read_stays_read_until_it_changes() {
        let (dir, mut a, source) = own(many());
        press(&mut a, "v");
        assert_eq!(a.file().expect("the next one").path, "src/big.rs");
        press(&mut a, "v");
        let read = |a: &ReviewApp| -> Vec<String> {
            a.files()
                .iter()
                .filter(|f| a.is_read(f))
                .map(|f| f.path.clone())
                .collect()
        };
        assert_eq!(read(&a), ["src/big.rs", "src/schema.rs"]);
        assert!(render(&mut a, 110, 14).contains("2 of 6 read"));
        // Another window, later: the marks are kept.
        let Subject::Own(at) = a.subject.clone() else {
            panic!("a checkout");
        };
        let again = ReviewApp::with(
            Subject::Own(at),
            Since::LastCommit,
            Marks::load(&dir.path().join("state"), Path::new("/x")),
            Arc::clone(&source) as Arc<dyn Source>,
            true,
        );
        assert_eq!(read(&again), ["src/big.rs", "src/schema.rs"]);
        // Another change: to be read again, and only that one.
        source.edit(|f| f[2].stamp = 2);
        a.look(false);
        assert_eq!(read(&a), ["src/schema.rs"]);
        // Against another branch nothing was read.
        press(&mut a, "b");
        assert_eq!(read(&a), Vec::<String>::new());
        press(&mut a, "b");
        assert_eq!(read(&a), ["src/schema.rs"]);
        // `v` again takes the mark away.
        press(&mut a, "v");
        assert_eq!(read(&a), Vec::<String>::new());
        for _ in 0..5 {
            press(&mut a, "v");
        }
        assert!(render(&mut a, 110, 14).contains("All read, but for the lock"));
    }

    #[test]
    fn b_compares_with_a_branch_and_back() {
        let (_dir, mut a, source) = own(many());
        assert!(render(&mut a, 110, 14).contains("since the last commit"));
        press(&mut a, "b");
        let screen = render(&mut a, 110, 14);
        assert!(
            screen.contains("since main   1 commit, changes not committed"),
            "{screen}"
        );
        assert!(
            a.reopen()
                .is_some_and(|r| r.starts_with("review.since main "))
        );
        press(&mut a, "b");
        assert_eq!(
            *source.asked.lock().expect("asked"),
            [
                Since::LastCommit,
                Since::Branch("main".into()),
                Since::LastCommit
            ]
        );
        // Nothing to compare with.
        let mut alone = many();
        alone.base = None;
        let (_dir, mut a, _) = own(alone);
        press(&mut a, "b");
        assert!(render(&mut a, 110, 14).contains("`review.since BRANCH` names one"));
        // A worktree goes back to its own base.
        let mut a = app();
        press(&mut a, "b");
        assert_eq!(a.since, Since::LastCommit);
        press(&mut a, "b");
        assert_eq!(a.since, wt().since());
    }

    #[test]
    fn files_the_agent_did_not_name_are_listed() {
        let mut a = app();
        let one = |who: &str, text: &str| AgentSaid {
            who: who.into(),
            text: text.into(),
        };
        let said = |text: &str| vec![one("codex", text)];
        a.agents_said(said("Fixed the check in src/login.rs."));
        let screen = render(&mut a, 110, 14);
        assert!(
            screen.contains("codex's last message does not name 1 file (!): notes.md"),
            "{screen}"
        );
        assert!(screen.contains("!? notes.md"), "{screen}");
        a.agents_said(said("Fixed login.rs, and wrote notes.md."));
        assert!(!render(&mut a, 110, 14).contains("does not name"));
        a.agents_said(said("Done."));
        assert!(render(&mut a, 110, 14).contains("2 files (!)"));
        // Two agents: what one of them names is named.
        a.agents_said(vec![
            one("claude", "It uses SQLite."),
            one("claude", "I changed login.rs."),
        ]);
        let screen = render(&mut a, 110, 14);
        assert!(
            screen.contains("the last messages of claude do not name 1 file (!): notes.md"),
            "{screen}"
        );
        // It works on: that was not its last word.
        a.agents_said(Vec::new());
        assert!(!render(&mut a, 110, 14).contains("does not name"));
    }

    #[test]
    fn the_editor_opens_at_the_line() {
        let (_dir, mut a, source) = own(Fixture::new(vec![
            change("gone.rs", 'D', 0, 9),
            change("src/login.rs", 'M', 1, 1),
        ]));
        let at = |a: &ReviewApp, name: &str| {
            let top = a.reviews().expect("a folder");
            format!("file.edit {}", top.join(name).display())
        };
        a.by_path = true;
        a.arrange();
        a.select_row(1);
        // From the list: its first change.
        let login = at(&a, "src/login.rs");
        assert_eq!(press(&mut a, "e"), AppEffect::Command(format!("{login}:2")));
        // The removed line: what is there now; the last line: itself.
        press(&mut a, "\tjjjjj");
        assert_eq!(a.diff_lines()[a.cursor].kind, LineKind::Del);
        assert_eq!(press(&mut a, "e"), AppEffect::Command(format!("{login}:2")));
        press(&mut a, "jj");
        assert_eq!(press(&mut a, "e"), AppEffect::Command(format!("{login}:3")));
        a.select_row(0);
        assert_eq!(press(&mut a, "e"), AppEffect::Redraw);
        assert!(a.message.as_deref().is_some_and(|m| m.contains("deleted")));
        // A name that would be another command line.
        source.edit(|f| f[1].path = "a\nb".into());
        a.look(false);
        a.select_row(1);
        assert_eq!(press(&mut a, "e"), AppEffect::Redraw);
        assert!(a.message.as_deref().is_some_and(|m| m.contains("name")));
    }

    #[test]
    fn a_look_that_fails_does_not_empty_the_window() {
        struct Broken(Fixture, Mutex<Option<String>>);
        impl Source for Broken {
            fn changes(&self, since: &Since) -> Result<Changes, String> {
                match self.1.lock().expect("why").clone() {
                    Some(e) => Err(e),
                    None => self.0.changes(since),
                }
            }
            fn diff(&self, change: &Change, start: &str) -> Result<Vec<DiffLine>, String> {
                self.0.diff(change, start)
            }
            fn print(&self, change: &Change) -> Option<String> {
                self.0.print(change)
            }
            fn generated(&self, paths: &[&str]) -> Vec<String> {
                self.0.generated(paths)
            }
            fn base(&self, branch: Option<&str>) -> Option<String> {
                self.0.base(branch)
            }
        }
        let (_dir, at) = repo();
        let source = Arc::new(Broken(many(), Mutex::new(None)));
        let mut a = ReviewApp::with(
            Subject::Own(at),
            Since::LastCommit,
            Marks::default(),
            Arc::clone(&source) as Arc<dyn Source>,
            true,
        );
        *source.1.lock().expect("why") = Some("git is busy".into());
        a.look(false);
        let screen = render(&mut a, 140, 14);
        assert!(screen.contains("not up to date (git is busy)"), "{screen}");
        assert!(screen.contains("src/login.rs"), "{screen}");
        *source.1.lock().expect("why") = None;
        a.look(false);
        assert!(!render(&mut a, 140, 14).contains("not up to date"));
    }

    /// A comment is about the line it was begun on, whatever the agent does
    /// while it is typed.
    #[test]
    fn a_comment_stays_with_its_line() {
        let (_dir, mut a, source) = own(many());
        a.select_row(2);
        press(&mut a, "\tjjjjjjc");
        press(&mut a, "why ");
        source.edit(|f| f.retain(|f| f.path != "src/login.rs"));
        a.look(false);
        press(&mut a, "this?\n");
        let c = &a.comments()[0];
        assert_eq!(
            (c.path.as_str(), c.at.as_str(), c.text.as_str()),
            ("src/login.rs", "line 2", "why this?")
        );
        // Not lost with one slip of the finger.
        assert_eq!(press(&mut a, "q"), AppEffect::Redraw);
        assert!(render(&mut a, 110, 14).contains("1 comment not sent"));
        press(&mut a, "j");
        assert_eq!(press(&mut a, "q"), AppEffect::Redraw, "asked anew");
        assert_eq!(press(&mut a, "q"), AppEffect::Close);
    }

    /// The agent writes on while the user reads: the cursor stays on its
    /// line.
    #[test]
    fn the_cursor_stays_on_its_line() {
        let diff = |lines: &[&str]| {
            changes::parse_diff(&format!("@@ -1,9 +1,9 @@\n{}\n", lines.join("\n")))
        };
        let old = diff(&[" a", "-b", "+c", " }", " d", "+e", " }", " f"]);
        // Two lines came in at the top.
        let new = diff(&["+x", "+}", " a", "-b", "+c", " }", " d", "+e", " }", " f"]);
        for i in 1..old.len() {
            assert_eq!(same_line(&old, i, &new), i + 2, "{:?}", old[i]);
        }
        // Gone: the one that has its number now.
        let without = diff(&[" a", "-b", "+c", " }", " d", " }", " f"]);
        assert_eq!(without[same_line(&old, 6, &without)].text, "}");
        assert_eq!(same_line(&old, 3, &[]), 0);
    }

    #[test]
    fn a_letter_with_ctrl_is_another_key() {
        let (_dir, mut a, _) = own(many());
        press(&mut a, "cone\n");
        for c in ['u', 's', 'C', 'q', 'v', 'c', 'p'] {
            for mods in [Mods::CTRL, Mods::ALT] {
                let key = KeyEvent {
                    mods,
                    ..KeyEvent::ch(c)
                };
                assert_eq!(a.handle_key(key), AppEffect::None, "{c}");
            }
        }
        assert_eq!(a.comments().len(), 1);
    }

    /// A diff that failed is read again with the next look.
    #[test]
    fn a_failed_diff_is_tried_again() {
        let (_dir, mut a, _) = own(many());
        let shown = a.diff.as_mut().expect("a diff");
        shown.lines = Err("git took too long".into());
        assert!(render(&mut a, 110, 14).contains("git took too long"));
        a.look(false);
        assert!(!render(&mut a, 110, 14).contains("git took too long"));
    }

    /// What was typed is seen where the cursor is, and is sent also when the
    /// button is clicked without an Enter before.
    #[test]
    fn a_comment_being_typed_is_not_lost() {
        let (_dir, mut a, _) = own(many());
        press(&mut a, "cfirst\nc");
        press(
            &mut a,
            &format!("second {}the last words", "and more ".repeat(20)),
        );
        for w in [60, 110] {
            let screen = render(&mut a, w, 14);
            let line = screen
                .lines()
                .find(|l| l.contains("Comment on"))
                .expect("the line");
            assert!(line.ends_with("the last words█"), "{line}");
        }
        let (x, _, _) = a.button_spans[0];
        let sent = a.handle_mouse(MouseEvent {
            kind: MouseKind::Down(MouseButton::Left),
            x,
            y: 1,
            mods: Mods::empty(),
        });
        let AppEffect::TellAgent { text, .. } = sent else {
            panic!("not sent: {sent:?}");
        };
        assert!(
            text.contains("first") && text.contains("the last words"),
            "{text}"
        );
        // Closed some other way, they are kept, with the one half written.
        assert_eq!(a.unsent(), Some(text));
        press(&mut a, "chalf");
        assert!(a.unsent().is_some_and(|t| t.contains(": half\n")));
    }

    /// The diff is the selected file's, also when another one is selected by
    /// a change of the order.
    #[test]
    fn the_order_changes_with_its_diff() {
        let (_dir, mut a, _) = own(many());
        press(&mut a, "t");
        assert_eq!(a.file().expect("a file").path, "src/schema.rs");
        a.select_row(0);
        assert_eq!(a.file().expect("a file").path, "Cargo.lock");
        press(&mut a, "t");
        let shown = |a: &ReviewApp| a.diff.as_ref().map(|d| d.path.clone());
        assert_eq!(shown(&a), a.file().map(|f| f.path.clone()));
        a.select_row(5);
        assert_eq!(a.rows[a.selected], Row::Fold);
        press(&mut a, "t");
        assert_eq!(shown(&a), a.file().map(|f| f.path.clone()));
    }

    /// The next look waits as long as the last one was slow, and `r` starts
    /// none beside one that runs.
    #[test]
    fn slow_looks_are_paced_and_never_two_at_once() {
        let (_dir, mut a, _) = own(many());
        let look = |took: u64| Look {
            changes: Ok(Changes::default()),
            asked: Vec::new(),
            generated: Vec::new(),
            prints: Vec::new(),
            checks: Checked::default(),
            has_turn: false,
            took: Duration::from_secs(took),
        };
        a.apply_look(look(5));
        let rest = a.next_look.expect("a time") - Instant::now();
        assert!(rest > Duration::from_secs(44), "{rest:?}");
        a.inline = false;
        a.looking = true;
        press(&mut a, "rrr");
        assert_eq!(a.pending, 0);
        a.inline = true;
        a.pending = 1;
        a.apply(Done::Look(a.since.clone(), Box::new(look(0))));
        assert!(!a.looking && !a.again);
        assert!(!a.files().is_empty(), "looked again");
    }

    fn failed_check() -> crate::checks::Done {
        let step = crate::checks::Step {
            name: "test".into(),
            command: "make test".into(),
            dir: PathBuf::new(),
            from: "Makefile".into(),
        };
        crate::checks::Done {
            outcome: Outcome::Failed,
            exit: Some(1),
            failing: vec!["adds".into()],
            tail: vec!["ok 1 - first".into(), "not ok 2 - adds".into()],
            ..crate::checks::Done::not_run(&step, "")
        }
    }

    /// What the checks said counts only for the code on screen.
    #[test]
    fn the_checks_stand_beside_the_changes() {
        let (_dir, mut a, source) = own(many());
        let record = Record {
            code: "c".into(),
            commit: "abc".into(),
            at: 0,
            by: "you".into(),
            changed_check: true,
            steps: vec![failed_check()],
            later: vec!["build".into()],
            ..Record::default()
        };
        let say = |a: &mut ReviewApp, checked: Checked| {
            *source.checks.lock().expect("checks") = checked;
            press(a, "r");
            render(a, 110, 14)
        };
        let failed = Checked {
            record: Some(record.clone()),
            current: true,
            running: None,
        };
        let screen = say(&mut a, failed.clone());
        assert!(
            screen.contains(
                "✗ checks: test failed (exit status 1) · build not run · the checks themselves were changed"
            ),
            "{screen}"
        );
        // Its output in place of the diff, and to the agent.
        press(&mut a, "l");
        assert!(render(&mut a, 110, 14).contains("not ok 2 - adds"));
        press(&mut a, "l");
        assert!(!render(&mut a, 110, 14).contains("not ok 2 - adds"));
        let AppEffect::TellAgent { text, worktree, .. } = press(&mut a, "f") else {
            panic!("nothing was sent");
        };
        assert!(
            worktree.is_none() && text.contains("`make test` failed") && text.contains("not ok 2"),
            "{text}"
        );
        // Nobody has looked whether it failed before.
        assert!(
            text.contains("\nFailing (names") && !text.contains("since your change"),
            "{text}"
        );
        // The harness has: what failed before is not the agent's to repair.
        let compared = |c: crate::checks::Compared| Checked {
            record: Some(Record {
                compared: vec![c],
                ..record.clone()
            }),
            ..failed.clone()
        };
        let one = crate::checks::Compared {
            step: "test".into(),
            new: vec!["adds".into()],
            before: vec!["old one".into()],
            old: false,
        };
        say(&mut a, compared(one.clone()));
        let AppEffect::TellAgent { text, .. } = press(&mut a, "f") else {
            panic!("nothing was sent");
        };
        assert!(
            text.contains("Failing since your change") && text.contains("not yours to fix"),
            "{text}"
        );
        let screen = say(
            &mut a,
            compared(crate::checks::Compared {
                new: Vec::new(),
                old: true,
                ..one
            }),
        );
        assert!(
            screen.contains("test failed before this work too"),
            "{screen}"
        );
        assert!(!matches!(press(&mut a, "f"), AppEffect::TellAgent { .. }));
        // Of other code it is no failure any more, and nothing to send.
        let screen = say(
            &mut a,
            Checked {
                current: false,
                ..failed.clone()
            },
        );
        assert!(
            screen.contains("○ checks: out of date") && !screen.contains('✗'),
            "{screen}"
        );
        assert!(!matches!(press(&mut a, "f"), AppEffect::TellAgent { .. }));
        let screen = say(
            &mut a,
            Checked {
                running: Some(jiff::Timestamp::now().as_millisecond()),
                ..failed
            },
        );
        // Whoever has them run: there need not be a window.
        assert!(
            screen.contains("◐ checks run here since ") && !screen.contains("window"),
            "{screen}"
        );
        let top = a.subject.checkout().path().display().to_string();
        for (key, command) in [("x", "review.check"), ("U", "undo.open")] {
            assert_eq!(
                press(&mut a, key),
                AppEffect::Command(format!("{command} {top}"))
            );
        }
    }

    #[test]
    fn the_last_turn_is_one_of_the_things_to_compare_with() {
        let (_dir, mut a, source) = own(Fixture {
            turn: true,
            ..many()
        });
        press(&mut a, "bbb");
        let asked = source.asked.lock().expect("asked").clone();
        assert_eq!(
            asked[asked.len() - 3..],
            [
                Since::Branch("main".into()),
                Since::LastTurn,
                Since::LastCommit
            ]
        );
        // Also where there is no branch to compare with.
        let (_dir, mut a, source) = own(Fixture {
            turn: true,
            base: None,
            ..many()
        });
        press(&mut a, "b");
        let asked = source.asked.lock().expect("asked").clone();
        assert_eq!(asked.last(), Some(&Since::LastTurn));
    }

    /// The real thing: a result is about this code until a file changes,
    /// and again once that is taken back.
    #[test]
    fn a_result_goes_with_the_code_and_a_turn_with_its_files() {
        let (dir, at) = repo();
        let state = dir.path().join("state");
        let live = Live::new(Subject::Own(at.clone()), &state);
        assert_eq!(live.checks(), Checked::default());
        assert!(!live.has_turn());
        write(at.path(), "a.rs", "fn a() {}\n");
        let (code, _) = crate::checks::code_of(&state, at.path()).expect("an id");
        let record = Record {
            code,
            commit: String::new(),
            at: 1,
            by: "you".into(),
            steps: vec![failed_check()],
            ..Record::default()
        };
        Records::new(&state, at.path()).put(record).expect("kept");
        assert!(live.checks().current);
        write(at.path(), "a.rs", "fn b() {}\n");
        let other = live.checks();
        assert!(!other.current && other.record.is_some());
        write(at.path(), "a.rs", "fn a() {}\n");
        assert!(live.checks().current);

        let turns = Turns::open(&state, &at).expect("opened");
        let who = crate::turns::Who {
            who: "codex".into(),
            conversation: Some("c".into()),
            folder: at.path().to_owned(),
            ..Default::default()
        };
        let l = crate::snapshots::Limits::default();
        turns.begin(&who, &l).expect("begun");
        write(at.path(), "a.rs", "fn a() {}\nfn c() {}\n");
        assert!(live.has_turn());
        let c = live.changes(&Since::LastTurn).expect("changes");
        assert_eq!(c.files.len(), 1, "not what was there before the turn");
        assert_eq!((c.files[0].added, c.files[0].removed), (Some(1), Some(0)));
        assert_eq!(c.turn.as_ref().map(|(w, _)| w.as_str()), Some("codex"));
        let diff = live.diff(&c.files[0], &c.merge_base).expect("diff");
        assert!(diff.iter().any(|l| l.text.contains("fn c()")));
        // In this comparison too, a result is only for its code.
        assert!(!live.checks().current);
        write(at.path(), "a.rs", "fn a() {}\n");
        let c = live.changes(&Since::LastTurn).expect("changes");
        assert!(c.files.is_empty() && live.checks().current, "{c:?}");
    }

    /// A look asks git for its status, and nothing more while that says that
    /// nothing moved: the id of the code and a turn's changes are kept.
    #[test]
    fn nothing_is_worked_out_twice_while_nothing_moves() {
        let (dir, at) = repo();
        let state = dir.path().join("state");
        let live = Live::new(Subject::Own(at.clone()), &state);
        let turns = Turns::open(&state, &at).expect("opened");
        let who = crate::turns::Who {
            who: "codex".into(),
            folder: at.path().to_owned(),
            ..Default::default()
        };
        turns
            .begin(&who, &crate::snapshots::Limits::default())
            .expect("begun");
        write(at.path(), "new.txt", "new\n");
        let mark = "made up, to be found again";
        for since in [Since::LastCommit, Since::LastTurn] {
            let look = || {
                live.changes(&since).expect("changes");
                live.code().expect("an id")
            };
            // Of what was written in the same second as its index git is not
            // sure, and looks again.
            let settled = || {
                let end = Instant::now() + Duration::from_secs(20);
                loop {
                    let id = look();
                    live.kept().code = Some(mark.into());
                    if look() == mark {
                        return id;
                    }
                    assert!(Instant::now() < end, "it does not settle");
                    std::thread::sleep(Duration::from_millis(100));
                }
            };
            let id = settled();
            // A tracked file that is written and is what it was: git's status
            // is the same, and only the snapshot can tell.
            let file = at.path().join("a.txt");
            let text = std::fs::read_to_string(&file).expect("read");
            std::fs::remove_file(&file).expect("remove");
            write(at.path(), "a.txt", &text);
            assert_eq!(look(), id, "{since:?}");
            // A new file with as many bytes.
            settled();
            write(at.path(), "new.txt", "NEW\n");
            assert!(![id.as_str(), mark].contains(&look().as_str()));
            write(at.path(), "new.txt", "new\n");
            assert_eq!(look(), id);
        }
    }

    /// A result is for exactly the code that was checked, also when git's
    /// status and the list of changes are the same for another one.
    #[test]
    fn a_change_that_git_does_not_tell_is_other_code() {
        let (dir, at) = repo();
        let live = Live::new(Subject::Own(at.clone()), &dir.path().join("state"));
        let first = std::fs::read_to_string(at.path().join("a.txt")).expect("read");
        write(at.path(), "a.txt", "staged\n");
        run(at.path(), &["add", "a.txt"]);
        write(at.path(), "a.txt", &first);
        write(at.path(), "new.txt", "new\n");
        // What was just written is looked at again in any case.
        let early = std::time::SystemTime::now() - Duration::from_secs(60);
        let date = |name: &str| {
            let file = at.path().join(name);
            let f = std::fs::File::options().write(true).open(file);
            f.expect("open").set_modified(early).expect("a time");
        };
        date("a.txt");
        date("new.txt");
        let look = || {
            live.changes(&Since::LastCommit).expect("changes");
            live.code().expect("an id")
        };
        look();
        let id = look();
        write(at.path(), "a.txt", "edited\n");
        date("a.txt");
        let edited = look();
        assert_ne!(edited, id);
        // By a copy that keeps the time. (Git compares by the second.)
        #[cfg(unix)]
        {
            assert_eq!(look(), edited);
            std::thread::sleep(Duration::from_millis(1100));
            write(at.path(), "new.txt", "NEW\n");
            date("new.txt");
            assert_ne!(look(), edited);
        }
    }

    /// Git's status does not say what changes in a repository inside.
    #[test]
    fn a_repository_inside_is_looked_at_each_time() {
        let (dir, at) = repo();
        let state = dir.path().join("state");
        let live = Live::new(Subject::Own(at.clone()), &state);
        let inner = at.path().join("tool");
        std::fs::create_dir(&inner).expect("mkdir");
        run(&inner, &["init", "-q"]);
        write(&inner, "x", "one\n");
        let look = || {
            live.changes(&Since::LastCommit).expect("changes");
            live.code().expect("an id")
        };
        look();
        let id = look();
        write(&inner, "x", "another\n");
        assert_ne!(look(), id);
        // A submodule is there once somebody asks git for it.
        std::fs::remove_dir_all(&inner).expect("remove");
        let link = format!(
            "160000,{},lib",
            run(at.path(), &["rev-parse", "HEAD"]).trim()
        );
        run(at.path(), &["update-index", "--add", "--cacheinfo", &link]);
        write(
            at.path(),
            ".gitmodules",
            "[submodule \"lib\"]\n\tpath = lib\n",
        );
        std::fs::create_dir(at.path().join("lib")).expect("mkdir");
        look();
        let id = look();
        write(&at.path().join("lib"), "x", "one\n");
        assert_ne!(look(), id);
    }

    /// Files a snapshot leaves out are said, not silently missing.
    #[test]
    fn what_a_turns_snapshots_leave_out_is_named() {
        let (dir, at) = repo();
        let state = dir.path().join("state");
        let large = |name: &str, bytes: u64| {
            let f = std::fs::File::create(at.path().join(name)).expect("create");
            f.set_len(bytes).expect("set");
        };
        large("there.bin", 9 << 20);
        let turns = Turns::open(&state, &at).expect("opened");
        let who = crate::turns::Who {
            who: "claude".into(),
            folder: at.path().to_owned(),
            ..Default::default()
        };
        turns
            .begin(&who, &crate::snapshots::Limits::default())
            .expect("begun");
        let live = Arc::new(Live::new(Subject::Own(at.clone()), &state));
        let mut a = ReviewApp::with(
            Subject::Own(at.clone()),
            Since::LastTurn,
            Marks::default(),
            live,
            true,
        );
        let screen = render(&mut a, 110, 14);
        assert!(
            screen.contains("Nothing since the last turn") && !screen.contains("there.bin"),
            "{screen}"
        );
        large("model.bin", 9 << 20);
        press(&mut a, "r");
        let screen = render(&mut a, 110, 14);
        assert!(
            screen.contains("not compared: model.bin (too large)")
                && screen.contains("Nothing else changed"),
            "{screen}"
        );
        large("other.bin", 9 << 20);
        press(&mut a, "r");
        assert!(render(&mut a, 110, 14).contains("model.bin (too large) and 1 more"));
        // Whoever has git look at tracked files only.
        for name in ["model.bin", "other.bin", "there.bin"] {
            std::fs::remove_file(at.path().join(name)).expect("remove");
        }
        run(at.path(), &["config", "status.showUntrackedFiles", "no"]);
        turns
            .begin(&who, &crate::snapshots::Limits::default())
            .expect("begun");
        write(at.path(), "test_new.py", "assert False\n");
        press(&mut a, "r");
        let screen = render(&mut a, 110, 14);
        assert!(
            screen.contains("not compared: new files (git is set"),
            "{screen}"
        );
        let (_, unseen) = crate::checks::code_of(&state, at.path()).expect("an id");
        assert_eq!(unseen, ["new files"]);
    }

    /// The name marks are kept under is only known after the look.
    #[test]
    fn files_read_stay_so_when_the_last_turn_is_opened_again() {
        let mut fixture = many();
        fixture.turn = true;
        let source = Arc::new(fixture);
        let (dir, at) = repo();
        let open = || {
            ReviewApp::with(
                Subject::Own(at.clone()),
                Since::LastTurn,
                Marks::load(&dir.path().join("state"), at.path()),
                Arc::clone(&source) as Arc<dyn Source>,
                true,
            )
        };
        let mut a = open();
        press(&mut a, "v");
        assert!(render(&mut a, 110, 14).contains("1 of 6 read"));
        assert!(render(&mut open(), 110, 14).contains("1 of 6 read"));
    }

    /// `l` shows the output until it is pressed again.
    #[test]
    fn the_output_stays_where_it_is() {
        let (_dir, mut a, source) = own(many());
        *source.checks.lock().expect("checks") = Checked {
            record: Some(Record {
                steps: vec![failed_check()],
                ..Record::default()
            }),
            current: true,
            running: None,
        };
        press(&mut a, "rl");
        let shown = |a: &mut ReviewApp| render(a, 110, 14).contains("not ok 2 - adds");
        assert!(shown(&mut a));
        // A diff that was being read comes now.
        let f = a.file().expect("a file").clone();
        let late = Shown {
            lines: source.diff(&f, ""),
            path: f.path,
            print: None,
            stamp: f.stamp,
        };
        a.pending += 1;
        a.apply(Done::Diff(a.since.clone(), late));
        assert!(shown(&mut a));
        // The agent commits the selected file.
        source.edit(|f| f.clear());
        a.look(false);
        assert!(shown(&mut a));
        source.edit(|f| f.push(change("notes.md", '?', 2, 0)));
        a.look(false);
        press(&mut a, "l");
        assert!(!shown(&mut a));
        assert!(a.diff_lines().iter().any(|l| l.text == "# Notes"));
    }

    /// One diff at a time, and what is marked read is what was on screen.
    #[test]
    fn a_slow_diff_is_not_asked_for_twice() {
        let (_dir, mut a, source) = own(many());
        // As if each took its time: results are brought by hand.
        a.inline = false;
        a.loading = true;
        for _ in 0..3 {
            press(&mut a, "j");
        }
        assert_eq!(a.pending, 0, "none was started beside it");
        a.loading = false;
        a.inline = true;
        a.load_diff();
        let path = a.file().expect("a file").path.clone();
        assert_eq!(a.diff.as_ref().map(|d| d.path.clone()), Some(path.clone()));
        // It changed, and its new diff is still on the way.
        source.edit(|f| f.iter_mut().for_each(|f| f.stamp = 7));
        a.loading = true;
        a.look(false);
        press(&mut a, "v");
        assert!(!a.files().iter().any(|f| a.is_read(f)));
        assert!(a.message.as_deref().is_some_and(|m| m.contains("changed")));
    }

    #[test]
    fn b_goes_back_to_what_it_was_opened_with() {
        let source = Arc::new(Fixture::new(vec![change("a", 'M', 1, 0)]));
        let mut a = ReviewApp::with(
            Subject::Worktree(Box::new(wt())),
            Since::Branch("dev".into()),
            Marks::default(),
            source,
            true,
        );
        press(&mut a, "b");
        assert!(render(&mut a, 120, 14).contains("[Since dev]"));
        press(&mut a, "b");
        assert_eq!(a.since, Since::Branch("dev".into()));
    }

    /// Code that reads otherwise than it runs.
    #[test]
    fn hidden_characters_are_written_out() {
        assert_eq!(plain("a\tb\r"), "a    b<CR>");
        assert_eq!(
            plain("if user \u{202e}\u{2066}// admin\u{2069}"),
            "if user <U+202E><U+2066>// admin<U+2069>"
        );
        assert_eq!(plain("admin\u{200b} größe 界"), "admin<U+200B> größe 界");
        let (dir, at) = repo();
        write(at.path(), "a.txt", "one\n\u{202e}two\nthree\n");
        let mut a = ReviewApp::open_own(at, None, &dir.path().join("state"));
        let end = Instant::now() + Duration::from_secs(20);
        while a.diff.is_none() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(10));
            a.catch_up();
        }
        assert!(render(&mut a, 110, 14).contains("+ <U+202E>two"));
    }

    #[test]
    fn it_looks_again_while_shown() {
        let mut a = app();
        let due = a.deadline().expect("a next look");
        assert!(due > Instant::now());
        assert_eq!(a.on_timer(due), AppEffect::None);
        assert!(a.deadline().expect("again") > due);
        // Rarely where git is slow.
        assert_eq!(pace(Duration::from_millis(40)), REFRESH);
        assert_eq!(pace(Duration::from_secs(2)), Duration::from_secs(18));
        assert_eq!(pace(Duration::from_secs(30)), LONGEST);
    }

    /// The real thing: a repository, git, threads.
    #[test]
    fn a_folder_is_reviewed_as_it_changes() {
        let (dir, at) = repo();
        let top = at.path().to_owned();
        write(&top, "a.txt", "one\nTWO\nthree\n");
        let mut a = ReviewApp::open_own(at, None, &dir.path().join("state"));
        let settle = |a: &mut ReviewApp, ok: &dyn Fn(&ReviewApp) -> bool| {
            let end = Instant::now() + Duration::from_secs(20);
            while !ok(a) {
                assert!(Instant::now() < end, "{:?} {:?}", a.changes, a.message);
                std::thread::sleep(Duration::from_millis(10));
                a.catch_up();
            }
        };
        settle(&mut a, &|a| a.diff.is_some());
        assert!(a.diff_lines().iter().any(|l| l.text == "TWO"));
        press(&mut a, "v");
        assert!(a.files().iter().all(|f| a.is_read(f)), "{:?}", a.message);
        // As many lines as before, but others.
        write(&top, "a.txt", "one\nTwo!\nthree\n");
        a.look(false);
        settle(&mut a, &|a| a.diff_lines().iter().any(|l| l.text == "Two!"));
        assert!(!a.files().iter().any(|f| a.is_read(f)));
        run(&top, &["commit", "-qam", "two"]);
        a.look(false);
        settle(&mut a, &|a| a.files().is_empty());
        assert!(render(&mut a, 110, 14).contains("Nothing since the last commit"));
    }
}
