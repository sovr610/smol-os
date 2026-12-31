// SPDX-License-Identifier: GPL-3.0-or-later
//! The undo window (`undo.open`, M14d, D-141): the agents' turns in a
//! checkout, what each changed, and the key that takes one back, or one of
//! its files.
//!
//! What a turn is and what may be written is decided in [`crate::turns`].
//! Before anything is written the window says what will happen to which
//! file and asks; what is there now is kept first, so that an undo is a turn
//! like the others and can be taken back too. Files that changed since are
//! left alone unless the user says otherwise.
//!
//! Nothing is read while the window is not on screen.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ratatui_core::buffer::Buffer;
use ratatui_core::layout::Rect as TuiRect;
use termos_core::app::{App, AppEffect, AppWaker, tui_style};
use termos_core::input::{KeyCode, KeyEvent, Mods, MouseButton, MouseEvent, MouseKind};
use termos_render::cell::{Attrs, Style};
use termos_render::theme::Theme;

use crate::changes::DiffLine;
use crate::checkout::{Checkout as _, Own};
use crate::review_app::{diff_row, fit, plain, plural, width};
use crate::turns::{Act, AskAgents, Closed, Failed, Plan, Turn, TurnFile, Turns, Undone};

/// How often the window looks for new turns while it is on screen.
const REFRESH: Duration = Duration::from_secs(3);

/// What the conversations are about, by their ids: from the agents' own
/// logs, when the user lets TermOS read them.
pub type Titles = Arc<dyn Fn(&BTreeSet<String>) -> HashMap<String, String> + Send + Sync>;

/// Where the turns come from (the repository, or a fixture).
pub trait Source: Send + Sync {
    fn turns(&self) -> Result<Vec<Turn>, String>;
    /// Why the files were not kept the last time.
    fn failed(&self) -> Option<Failed> {
        None
    }
    fn diff(&self, file: &TurnFile) -> Result<Vec<DiffLine>, String>;
    fn plan(&self, turn: &Turn, only: Option<&[String]>) -> Result<Plan, String>;
    fn undo(&self, plan: &Plan, anyway: &BTreeSet<String>) -> Result<Undone, String>;
}

/// The turns of the last so many days.
struct Live(Turns, u16);

impl Source for Live {
    fn turns(&self) -> Result<Vec<Turn>, String> {
        if let Err(e) = self.0.end_abandoned() {
            // The next look tries it again.
            tracing::debug!("turns whose agents are gone: {e}");
        }
        Ok(self.0.list_of(self.1))
    }
    fn failed(&self) -> Option<Failed> {
        self.0.failed(self.1)
    }
    fn diff(&self, file: &TurnFile) -> Result<Vec<DiffLine>, String> {
        self.0.diff(file).map_err(|e| e.to_string())
    }
    fn plan(&self, turn: &Turn, only: Option<&[String]>) -> Result<Plan, String> {
        self.0.plan(turn, only).map_err(|e| e.to_string())
    }
    fn undo(&self, plan: &Plan, anyway: &BTreeSet<String>) -> Result<Undone, String> {
        self.0.undo(plan, anyway).map_err(|e| e.to_string())
    }
}

enum Done {
    /// What was not kept, and how long it took.
    Turns(Result<Vec<Turn>, String>, Option<Failed>, Duration),
    Titles(HashMap<String, String>),
    /// Of the turn and the path.
    Diff(String, String, Result<Vec<DiffLine>, String>),
    Plan(Result<Plan, String>),
    Undone(Result<Undone, String>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Focus {
    Turns,
    Files,
    /// One file's diff, in the files' place.
    Diff,
}

pub struct TurnsApp {
    label: String,
    top: PathBuf,
    days: u16,
    source: Arc<dyn Source>,
    titles: Option<Titles>,
    /// Conversations asked for a title already.
    asked: BTreeSet<String>,
    named: HashMap<String, String>,
    turns: Option<Result<Vec<Turn>, String>>,
    failed: Option<Failed>,
    selected: usize,
    turn_top: usize,
    file: usize,
    file_top: usize,
    focus: Focus,
    diff: Option<(String, String, Result<Vec<DiffLine>, String>)>,
    diff_top: usize,
    /// What will happen, waiting for a yes.
    plan: Option<Plan>,
    /// That is being worked out. One at a time: another question must not
    /// take the place of the one that is being answered.
    asking: bool,
    /// Files are being written: nothing else may be asked for.
    undoing: bool,
    message: Option<String>,
    inbox: Arc<Mutex<Vec<Done>>>,
    waker: Arc<Mutex<Option<AppWaker>>>,
    pending: usize,
    inline: bool,
    next_look: Option<Instant>,
    button_spans: Vec<(u16, u16, char)>,
    /// The lists' first row and how many there are.
    body: (u16, u16),
    turns_width: u16,
}

impl std::fmt::Debug for TurnsApp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnsApp")
            .field("checkout", &self.label)
            .finish_non_exhaustive()
    }
}

/// `14:32`, or with the day when it was another one.
pub fn when(ms: i64) -> String {
    let zone = jiff::tz::TimeZone::system();
    let Ok(at) = jiff::Timestamp::from_millisecond(ms) else {
        return String::new();
    };
    let at = at.to_zoned_datetime(zone.clone());
    let today = jiff::Timestamp::now().to_zoned_datetime(zone).date();
    if at.date() == today {
        at.strftime("%H:%M").to_string()
    } else {
        at.strftime("%b %d %H:%M").to_string()
    }
}

impl std::fmt::Display for Failed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (at, why) = (when(self.at), &self.why);
        match &self.who {
            Some(who) => write!(f, "Not kept at {who}'s prompt of {at}: {why}"),
            None => write!(f, "The end of a turn was not kept at {at}: {why}"),
        }
    }
}

/// `+12 -3`, or `bin`; nothing when they were not counted.
fn counts(f: &TurnFile) -> String {
    match (f.added, f.removed) {
        (Some(a), Some(r)) => format!("+{a} -{r}"),
        _ if f.uncounted => String::new(),
        _ => "bin".into(),
    }
}

fn status(f: &TurnFile) -> char {
    match (&f.before, &f.after) {
        (None, _) => 'A',
        (_, None) if !f.there => 'D',
        _ => 'M',
    }
}

impl TurnsApp {
    /// `ask`: tells which agents still run ([`Turns::asking`]).
    pub fn open(
        own: &Own,
        state_dir: &Path,
        days: u16,
        titles: Option<Titles>,
        ask: Option<AskAgents>,
    ) -> Self {
        let opened = Turns::open(state_dir, own).map(|t| match ask {
            Some(ask) => t.asking(ask),
            None => t,
        });
        let label = own.label();
        let top = own.path().to_owned();
        match opened {
            Ok(t) => Self::with(label, top, days, Arc::new(Live(t, days)), titles, false),
            Err(e) => {
                let mut app = Self::with(
                    label,
                    top,
                    days,
                    Arc::new(Broken(e.to_string())),
                    None,
                    true,
                );
                app.next_look = None;
                app
            }
        }
    }

    fn with(
        label: String,
        top: PathBuf,
        days: u16,
        source: Arc<dyn Source>,
        titles: Option<Titles>,
        inline: bool,
    ) -> Self {
        let mut app = Self {
            label,
            top,
            days,
            source,
            titles,
            asked: BTreeSet::new(),
            named: HashMap::new(),
            turns: None,
            failed: None,
            selected: 0,
            turn_top: 0,
            file: 0,
            file_top: 0,
            focus: Focus::Turns,
            diff: None,
            diff_top: 0,
            plan: None,
            asking: false,
            undoing: false,
            message: None,
            inbox: Arc::new(Mutex::new(Vec::new())),
            waker: Arc::new(Mutex::new(None)),
            pending: 0,
            inline,
            next_look: None,
            button_spans: Vec::new(),
            body: (0, 0),
            turns_width: 0,
        };
        app.look();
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

    fn look(&mut self) {
        self.next_look = Some(Instant::now() + REFRESH);
        let source = Arc::clone(&self.source);
        self.run(move || {
            let start = Instant::now();
            let found = source.turns();
            Done::Turns(found, source.failed(), start.elapsed())
        });
    }

    fn list(&self) -> &[Turn] {
        match &self.turns {
            Some(Ok(t)) => t,
            _ => &[],
        }
    }

    fn turn(&self) -> Option<&Turn> {
        self.list().get(self.selected)
    }

    fn file(&self) -> Option<&TurnFile> {
        self.turn()?.files.get(self.file)
    }

    fn apply(&mut self, done: Done) {
        self.pending = self.pending.saturating_sub(1);
        match done {
            Done::Turns(found, failed, took) => {
                self.failed = failed;
                // In a large folder a look takes long: at most a tenth of
                // the time goes into it.
                self.next_look = Some(Instant::now() + REFRESH.max(took * 9));
                self.apply_turns(found);
            }
            Done::Titles(t) => self.named.extend(t),
            Done::Diff(turn, path, lines) => {
                let here = self.turn().is_some_and(|t| t.id == turn)
                    && self.file().is_some_and(|f| f.path == path);
                if here {
                    self.diff = Some((turn, path, lines));
                }
            }
            Done::Plan(Ok(plan)) => {
                self.asking = false;
                self.message = None;
                // The user may have looked at another turn meanwhile, or a new
                // one came in: the question is about this one.
                if let Some(at) = self.list().iter().position(|t| t.id == plan.turn.id) {
                    self.select(at);
                }
                self.plan = Some(plan);
            }
            Done::Plan(Err(e)) => {
                self.asking = false;
                self.message = Some(e);
            }
            Done::Undone(done) => {
                self.undoing = false;
                self.message = Some(match done {
                    Ok(u) => said(&u),
                    Err(e) => e,
                });
                // The undo is at the top of the list.
                self.selected = 0;
                self.file = 0;
                self.focus = Focus::Turns;
                self.look();
            }
        }
    }

    fn apply_turns(&mut self, found: Result<Vec<Turn>, String>) {
        if let (Err(e), Some(Ok(_))) = (&found, &self.turns) {
            self.message = Some(e.clone());
            return;
        }
        let was = self.turn().map(|t| t.id.clone());
        let was_file = self.file().map(|f| f.path.clone());
        self.turns = Some(found);
        if let Some(at) = was.and_then(|id| self.list().iter().position(|t| t.id == id)) {
            // A new turn came in above it.
            if self.selected > 0 || self.focus != Focus::Turns || self.plan.is_some() {
                self.selected = at;
            }
        }
        self.selected = self.selected.min(self.list().len().saturating_sub(1));
        let files = self.turn().map_or(0, |t| t.files.len());
        self.file = was_file
            .and_then(|p| self.turn()?.files.iter().position(|f| f.path == p))
            .unwrap_or(self.file)
            .min(files.saturating_sub(1));
        if files == 0 {
            self.focus = Focus::Turns;
        }
        let new: BTreeSet<String> = self
            .list()
            .iter()
            .filter_map(|t| t.conversation.clone())
            .filter(|c| !self.asked.contains(c))
            .collect();
        if let Some(titles) = self.titles.clone().filter(|_| !new.is_empty()) {
            self.asked.extend(new.iter().cloned());
            self.run(move || Done::Titles(titles(&new)));
        }
    }

    /// Whether an agent's turn is under way here.
    fn at_work(&self) -> Option<&Turn> {
        self.list().iter().find(|t| t.closed == Closed::Open)
    }

    fn select(&mut self, to: usize) -> AppEffect {
        let n = self.list().len();
        if n == 0 {
            return AppEffect::None;
        }
        let to = to.min(n - 1);
        if to != self.selected {
            self.selected = to;
            self.file = 0;
            self.file_top = 0;
            self.diff = None;
        }
        AppEffect::Redraw
    }

    fn select_file(&mut self, to: usize) -> AppEffect {
        let n = self.turn().map_or(0, |t| t.files.len());
        if n == 0 {
            return AppEffect::None;
        }
        self.file = to.min(n - 1);
        AppEffect::Redraw
    }

    fn open_diff(&mut self) -> AppEffect {
        let (Some(turn), Some(file)) = (self.turn().cloned(), self.file().cloned()) else {
            return AppEffect::None;
        };
        self.focus = Focus::Diff;
        self.diff = None;
        self.diff_top = 0;
        let source = Arc::clone(&self.source);
        self.run(move || {
            let lines = source.diff(&file);
            Done::Diff(turn.id, file.path, lines)
        });
        AppEffect::Redraw
    }

    /// `u`: looks at what taking it back would do.
    fn ask(&mut self) -> AppEffect {
        let Some(turn) = self.turn().filter(|_| !self.asking).cloned() else {
            return AppEffect::None;
        };
        if turn.files.is_empty() {
            self.message = Some("This turn changed no files".into());
            return AppEffect::Redraw;
        }
        let only = match self.focus {
            Focus::Turns => None,
            _ => self.file().map(|f| vec![f.path.clone()]),
        };
        self.asking = true;
        self.message = Some("Looking at what is there now…".into());
        let source = Arc::clone(&self.source);
        self.run(move || Done::Plan(source.plan(&turn, only.as_deref())));
        AppEffect::Redraw
    }

    /// Yes: `anyway` also the files that changed since.
    fn undo(&mut self, anyway: bool) -> AppEffect {
        let Some(plan) = self.plan.take() else {
            return AppEffect::None;
        };
        let named: BTreeSet<String> = if anyway {
            plan.changed_since().map(str::to_owned).collect()
        } else {
            BTreeSet::new()
        };
        if plan.acts().next().is_none() && named.is_empty() {
            self.message = Some("Nothing to take back".into());
            return AppEffect::Redraw;
        }
        self.undoing = true;
        self.message = Some("Taking it back…".into());
        let source = Arc::clone(&self.source);
        self.run(move || Done::Undone(source.undo(&plan, &named)));
        AppEffect::Redraw
    }

    /// The question, line by line.
    fn question(&self, plan: &Plan) -> Vec<(String, bool)> {
        let t = &plan.turn;
        let mut out = vec![(
            if t.undoes.is_some() {
                format!("Take back the undo of {}?", when(t.before.at))
            } else {
                format!("Take back {}'s turn of {}?", t.who, when(t.before.at))
            },
            true,
        )];
        let mut quiet = Vec::new();
        for f in &plan.steps {
            let path = plain(&f.path);
            match &f.act {
                Act::Already => {}
                Act::Write if f.now.is_none() => {
                    out.push((format!("  {path}  is brought back"), true))
                }
                Act::Write => out.push((format!("  {path}  as it was before"), true)),
                Act::Delete => out.push((format!("  {path}  is deleted: the turn made it"), true)),
                Act::Merge(_) => out.push((
                    format!("  {path}  without this turn's lines; those changed since stay"),
                    true,
                )),
                Act::Keep(why) => quiet.push((format!("  {path}  stays: {why}"), false)),
            }
        }
        if plan.acts().next().is_none() {
            out.push((
                "  Nothing: these files are as they were, or stay".into(),
                true,
            ));
        }
        out.extend(quiet);
        out.push((String::new(), false));
        if let Some(t) = self.at_work() {
            out.push((
                format!(
                    "{} is working here now, and may write these files again.",
                    t.who
                ),
                true,
            ));
        }
        out.push((
            "The files as they are now are kept: the undo can be taken back.".into(),
            false,
        ));
        if t.after.as_ref().is_some_and(|a| a.head != t.before.head) {
            out.push((
                "The commits made in this turn stay; only the files change.".into(),
                false,
            ));
        }
        out
    }

    fn buttons(&self) -> Vec<(String, char)> {
        if let Some(plan) = &self.plan {
            let mut v = Vec::new();
            if plan.acts().next().is_some() {
                v.push((format!("Yes, {}", plural(plan.acts().count(), "file")), 'y'));
            }
            let since = plan.changed_since().count();
            if since > 0 {
                v.push((format!("Also the {since} changed since"), 'a'));
            }
            v.push(("No".into(), 'n'));
            return v;
        }
        let one = self.focus != Focus::Turns;
        vec![
            (
                if one {
                    "Take back this file"
                } else {
                    "Take back this turn"
                }
                .to_owned(),
                'u',
            ),
            ("Review the last turn".to_owned(), 'R'),
        ]
    }

    fn press(&mut self, c: char) -> AppEffect {
        if self.undoing {
            return AppEffect::None;
        }
        if self.plan.is_some() {
            return match c {
                'y' => self.undo(false),
                'a' if self
                    .plan
                    .as_ref()
                    .is_some_and(|p| p.changed_since().next().is_some()) =>
                {
                    self.undo(true)
                }
                'n' | 'q' => {
                    self.plan = None;
                    AppEffect::Redraw
                }
                _ => AppEffect::None,
            };
        }
        match c {
            'u' => self.ask(),
            'R' => AppEffect::Command(format!("review.turn {}", self.top.display())),
            'r' => {
                self.look();
                AppEffect::Redraw
            }
            'q' => AppEffect::Close,
            _ => AppEffect::None,
        }
    }

    /// `14:32 claude  3 files +40 -2  Fix the login`.
    fn turn_row(&self, t: &Turn) -> String {
        let who = match (&t.undoes, t.closed) {
            (Some(_), _) => "undo".to_owned(),
            (None, Closed::Open) => format!("{} works", t.who),
            _ => t.who.clone(),
        };
        let mut row = format!(
            "{} {who}  {}",
            when(t.before.at),
            plural(t.files.len() + t.more, "file"),
        );
        if !t.files.iter().any(|f| f.uncounted) {
            let sum = |n: fn(&TurnFile) -> Option<u32>| {
                let each = t.files.iter().filter_map(n);
                each.fold(0u32, u32::saturating_add)
            };
            let (a, r) = (sum(|f| f.added), sum(|f| f.removed));
            row.push_str(&format!(" +{a} -{r}"));
        }
        if let Some(title) = t.conversation.as_ref().and_then(|c| self.named.get(c)) {
            row.push_str(&format!("  {}", plain(title)));
        }
        row
    }

    /// What the user should know of a turn before its files.
    fn notes(t: &Turn) -> Vec<String> {
        let mut out = Vec::new();
        if t.closed == Closed::NextPrompt {
            out.push("Its end is not certain: your own edits around it are in it too".into());
        }
        if !t.beside.is_empty() {
            let mut who = t.beside.clone();
            who.sort_unstable();
            who.dedup();
            out.push(format!(
                "{} worked here at the same time: its changes are in it too",
                who.join(" and ")
            ));
        }
        if t.more > 0 {
            out.push(format!("{} more files not listed", t.more));
        }
        let left: Vec<&crate::snapshots::LeftOut> = t
            .before
            .left_out
            .iter()
            .chain(t.after.iter().flat_map(|a| &a.left_out))
            .collect();
        if let Some(l) = left.first() {
            let paths: BTreeSet<&str> = left.iter().map(|l| l.path.as_str()).collect();
            let more = match paths.len() {
                1 => String::new(),
                n => format!(" and {} more", n - 1),
            };
            out.push(format!(
                "Not kept: {} ({}){more}",
                plain(&l.path),
                l.why.text()
            ));
        }
        out
    }
}

/// What an undo did.
fn said(u: &Undone) -> String {
    let mut m = match u.done.len() {
        0 => "Nothing was changed".to_owned(),
        n => format!("Took back {}", plural(n, "file")),
    };
    if !u.kept.is_empty() {
        m.push_str(&format!("; {} stayed", plural(u.kept.len(), "file")));
    }
    if !u.done.is_empty() {
        m.push_str(". It is a turn of its own now: u there brings them back");
    }
    m
}

/// A folder whose turns cannot be read.
struct Broken(String);

impl Source for Broken {
    fn turns(&self) -> Result<Vec<Turn>, String> {
        Err(self.0.clone())
    }
    fn diff(&self, _: &TurnFile) -> Result<Vec<DiffLine>, String> {
        Err(self.0.clone())
    }
    fn plan(&self, _: &Turn, _: Option<&[String]>) -> Result<Plan, String> {
        Err(self.0.clone())
    }
    fn undo(&self, _: &Plan, _: &BTreeSet<String>) -> Result<Undone, String> {
        Err(self.0.clone())
    }
}

impl App for TurnsApp {
    fn title(&self) -> String {
        format!("Undo: {}", self.label)
    }

    fn icon(&self) -> termos_render::icons::Icon {
        termos_render::icons::Icon::Git
    }

    fn reopen(&self) -> Option<String> {
        Some(format!("undo.open {}", self.top.display()))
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
            // The question on screen is about what was there when it came.
            if self.pending == 0 && self.plan.is_none() {
                self.look();
            } else {
                self.next_look = Some(now + REFRESH);
            }
        }
        AppEffect::None
    }

    fn handle_key(&mut self, key: KeyEvent) -> AppEffect {
        if key.mods.intersects(Mods::CTRL | Mods::ALT) {
            return AppEffect::None;
        }
        let had = !self.undoing && self.plan.is_none() && self.message.take().is_some();
        let page = usize::from(self.body.1.max(2) - 1);
        let effect = match (key.code, self.focus) {
            (KeyCode::Char(c), _) if c != 'j' && c != 'k' && c != ' ' => self.press(c),
            (KeyCode::Esc, _) if self.plan.is_some() => self.press('n'),
            _ if self.plan.is_some() || self.undoing => AppEffect::None,
            (KeyCode::Esc | KeyCode::Left, Focus::Diff) => {
                self.focus = Focus::Files;
                AppEffect::Redraw
            }
            (KeyCode::Esc | KeyCode::Left, Focus::Files) => {
                self.focus = Focus::Turns;
                AppEffect::Redraw
            }
            (KeyCode::Esc, Focus::Turns) => AppEffect::Close,
            (KeyCode::Enter | KeyCode::Right | KeyCode::Tab, Focus::Turns) => {
                if self.turn().is_some_and(|t| !t.files.is_empty()) {
                    self.focus = Focus::Files;
                }
                AppEffect::Redraw
            }
            (KeyCode::Enter | KeyCode::Right, Focus::Files) => self.open_diff(),
            (KeyCode::Tab | KeyCode::BackTab, _) => {
                self.focus = Focus::Turns;
                AppEffect::Redraw
            }
            (KeyCode::Down | KeyCode::Char('j'), Focus::Turns) => self.select(self.selected + 1),
            (KeyCode::Up | KeyCode::Char('k'), Focus::Turns) => {
                self.select(self.selected.saturating_sub(1))
            }
            (KeyCode::Down | KeyCode::Char('j'), Focus::Files) => self.select_file(self.file + 1),
            (KeyCode::Up | KeyCode::Char('k'), Focus::Files) => {
                self.select_file(self.file.saturating_sub(1))
            }
            (KeyCode::Down | KeyCode::Char('j'), Focus::Diff) => self.scroll(1),
            (KeyCode::Up | KeyCode::Char('k'), Focus::Diff) => self.scroll(-1),
            (KeyCode::PageDown | KeyCode::Char(' '), Focus::Diff) => {
                self.scroll(isize::try_from(page).unwrap_or(1))
            }
            (KeyCode::PageUp, Focus::Diff) => self.scroll(-isize::try_from(page).unwrap_or(1)),
            _ => AppEffect::None,
        };
        match effect {
            AppEffect::None if had => AppEffect::Redraw,
            e => e,
        }
    }

    fn handle_mouse(&mut self, event: MouseEvent) -> AppEffect {
        let (top, height) = self.body;
        let inside = event.y >= top && event.y < top + height;
        let left = event.x < self.turns_width;
        match event.kind {
            MouseKind::Down(MouseButton::Left) if event.y == 1 => {
                let hit = self
                    .button_spans
                    .iter()
                    .find(|(x, w, _)| event.x >= *x && event.x < x + w)
                    .map(|(_, _, key)| *key);
                hit.map_or(AppEffect::None, |key| self.press(key))
            }
            _ if self.plan.is_some() || self.undoing => AppEffect::None,
            MouseKind::Down(MouseButton::Left) if inside && left => {
                self.focus = Focus::Turns;
                self.select(self.turn_top + usize::from(event.y - top))
            }
            MouseKind::Down(MouseButton::Left) if inside && self.focus != Focus::Diff => {
                let notes = self.turn().map_or(0, |t| Self::notes(t).len());
                let row = usize::from(event.y - top);
                match row.checked_sub(notes).map(|r| r + self.file_top) {
                    Some(r) if self.turn().is_some_and(|t| r < t.files.len()) => {
                        let again = self.focus == Focus::Files && self.file == r;
                        self.focus = Focus::Files;
                        self.file = r;
                        if again {
                            return self.open_diff();
                        }
                        AppEffect::Redraw
                    }
                    _ => AppEffect::None,
                }
            }
            MouseKind::ScrollDown if left => self.select(self.selected + 1),
            MouseKind::ScrollUp if left => self.select(self.selected.saturating_sub(1)),
            MouseKind::ScrollDown if self.focus == Focus::Diff => self.scroll(3),
            MouseKind::ScrollUp if self.focus == Focus::Diff => self.scroll(-3),
            MouseKind::ScrollDown => self.select_file(self.file + 1),
            MouseKind::ScrollUp => self.select_file(self.file.saturating_sub(1)),
            _ => AppEffect::None,
        }
    }

    fn render(&mut self, area: TuiRect, buf: &mut Buffer, theme: &Theme) {
        if area.height < 8 || area.width < 40 {
            return;
        }
        let c = &theme.colors;
        let w = usize::from(area.width - 2);
        let put = |buf: &mut Buffer, x: u16, y: u16, text: &str, max: usize, style: Style| {
            buf.set_stringn(x, y, fit(text, max), max, tui_style(style));
        };
        let muted = Style::new().fg(c.muted);
        let fg = Style::new().fg(c.fg);
        put(
            buf,
            area.x + 1,
            area.y,
            &self.label,
            w,
            fg.attrs(Attrs::BOLD),
        );
        let kept = match &self.turns {
            None => "looking…".to_owned(),
            Some(Err(_)) => String::new(),
            Some(Ok(t)) => format!(
                "{}, kept for {}",
                plural(t.len(), "turn"),
                plural(usize::from(self.days), "day")
            ),
        };
        let sx = area.x + 1 + width(&fit(&self.label, w)) + 3;
        if sx < area.right() {
            put(
                buf,
                sx,
                area.y,
                &kept,
                usize::from(area.right() - sx),
                muted,
            );
        }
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
        let top = area.y + 2;
        let height = area.height - 5;
        let rows = usize::from(height);
        self.body = (top - area.y, height);
        let left_w = (area.width * 2 / 5).clamp(24, 60);
        self.turns_width = left_w;
        if self.selected < self.turn_top {
            self.turn_top = self.selected;
        } else if self.selected >= self.turn_top + rows {
            self.turn_top = self.selected + 1 - rows;
        }
        match &self.turns {
            Some(Err(e)) => put(buf, area.x + 1, top, e, w, Style::new().fg(c.error)),
            Some(Ok(t)) if t.is_empty() => {
                for (y, line) in (top..).zip([
                    "No turn kept here.",
                    "",
                    "The files are kept when an agent in a TermOS window gets a",
                    "prompt here and when it is done: Claude Code, Codex, Gemini",
                    "CLI and TermOS's own agent. It needs a git repository.",
                ]) {
                    put(buf, area.x + 1, y, line, w, muted);
                }
            }
            _ => {}
        }
        let shown: Vec<(usize, String, bool)> = self
            .list()
            .iter()
            .enumerate()
            .skip(self.turn_top)
            .take(rows)
            .map(|(i, t)| (i, self.turn_row(t), t.undoes.is_some()))
            .collect();
        for (y, (i, line, quiet)) in (top..).zip(shown) {
            let mut style = if quiet { muted } else { fg };
            if i == self.selected {
                style = if self.focus == Focus::Turns {
                    c.selected(style)
                } else {
                    style.attrs(Attrs::BOLD)
                };
            }
            put(buf, area.x + 1, y, &line, usize::from(left_w - 2), style);
        }
        if !self.list().is_empty() {
            for y in top..top + height {
                put(buf, area.x + left_w, y, "│", 1, Style::new().fg(c.border));
            }
            let rx = area.x + left_w + 2;
            let rw = usize::from(area.right().saturating_sub(rx));
            self.render_right(
                buf,
                theme,
                TuiRect::new(rx, top, u16::try_from(rw).unwrap_or(0), height),
            );
        }
        let cy = area.bottom() - 3;
        if let Some(m) = &self.message {
            put(buf, area.x + 1, cy, m, w, Style::new().fg(c.accent));
        } else if let Some(f) = &self.failed {
            let text = plain(&f.to_string());
            put(buf, area.x + 1, cy, &text, w, Style::new().fg(c.error));
        }
        put(
            buf,
            area.x + 1,
            area.bottom() - 2,
            "Not kept: files git ignores, files outside this folder, databases, what a command did elsewhere",
            w,
            muted,
        );
        let keys = if self.plan.is_some() {
            "y takes it back · n leaves everything as it is"
        } else {
            "↑↓ move · Enter files, then the diff · u take back · R review the last turn · r refresh · q close"
        };
        put(buf, area.x + 1, area.bottom() - 1, keys, w, muted);
    }
}

impl TurnsApp {
    fn scroll(&mut self, by: isize) -> AppEffect {
        let n = match &self.diff {
            Some((_, _, Ok(l))) => l.len(),
            _ => 0,
        };
        self.diff_top = self
            .diff_top
            .saturating_add_signed(by)
            .min(n.saturating_sub(1));
        AppEffect::Redraw
    }

    /// The question, a diff, or the selected turn's files.
    fn render_right(&mut self, buf: &mut Buffer, theme: &Theme, at: TuiRect) {
        let c = &theme.colors;
        let muted = Style::new().fg(c.muted);
        let fg = Style::new().fg(c.fg);
        let w = usize::from(at.width);
        let rows = usize::from(at.height);
        let put = |buf: &mut Buffer, y: u16, text: &str, style: Style| {
            buf.set_stringn(at.x, y, fit(text, w), w, tui_style(style));
        };
        if let Some(plan) = &self.plan {
            let lines = self.question(plan);
            // The end says what is kept: a long list loses its middle.
            let cut = lines.len().saturating_sub(rows);
            let tail = lines.iter().rposition(|(l, _)| l.is_empty()).unwrap_or(0);
            let shown = lines
                .iter()
                .enumerate()
                .filter(|(i, _)| cut == 0 || *i >= tail || *i + cut < tail);
            for (y, (_, (line, loud))) in (at.y..at.bottom()).zip(shown) {
                put(buf, y, line, if *loud { fg } else { muted });
            }
            if cut > 0 && tail > cut {
                let y = at.y + u16::try_from(tail - cut - 1).unwrap_or(0);
                put(
                    buf,
                    y,
                    &format!("{:w$}", format!("  … and {} more", cut + 1)),
                    muted,
                );
            }
            return;
        }
        if self.focus == Focus::Diff {
            match &self.diff {
                None => put(buf, at.y, "Looking…", muted),
                Some((_, _, Err(e))) => put(buf, at.y, e, Style::new().fg(c.error)),
                Some((_, _, Ok(lines))) => {
                    for (y, l) in (at.y..at.bottom()).zip(lines.iter().skip(self.diff_top)) {
                        let (text, style) = diff_row(l, c);
                        put(buf, y, &text, style);
                    }
                }
            }
            return;
        }
        let Some(turn) = self.turn().cloned() else {
            return;
        };
        let mut y = at.y;
        for note in Self::notes(&turn) {
            if y < at.bottom() {
                put(buf, y, &note, muted);
                y += 1;
            }
        }
        if turn.files.is_empty() && y < at.bottom() {
            put(buf, y, "No files changed so far", muted);
        }
        let room = rows.saturating_sub(usize::from(y - at.y)).max(1);
        if self.file < self.file_top {
            self.file_top = self.file;
        } else if self.file >= self.file_top + room {
            self.file_top = self.file + 1 - room;
        }
        for (y, (i, f)) in (y..at.bottom()).zip(turn.files.iter().enumerate().skip(self.file_top)) {
            let n = counts(f);
            let name_w = w.saturating_sub(3 + n.len());
            let name = fit(&plain(&f.path), name_w);
            let gap = name_w.saturating_sub(usize::from(width(&name)));
            let line = format!("{} {name}{} {n}", status(f), " ".repeat(gap));
            let mut style = fg;
            if i == self.file && self.focus == Focus::Files {
                style = c.selected(style);
            }
            put(buf, y, &line, style);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::changes::tests::{repo, run as git, write};
    use crate::snapshots::Limits;
    use crate::turns::Who;

    const W: u16 = 110;
    const H: u16 = 16;

    fn agent(own: &Own, who: &str, conversation: &str) -> Who {
        Who {
            who: who.into(),
            conversation: Some(conversation.into()),
            folder: own.path().to_owned(),
            ..Who::default()
        }
    }

    fn state(own: &Own) -> PathBuf {
        own.path().with_file_name("state")
    }

    /// `work` as a turn of Claude Code.
    fn turn(own: &Own, conversation: &str, work: impl FnOnce(&Path)) {
        let turns = Turns::open(&state(own), own).expect("opened");
        let l = Limits::default();
        turns
            .begin(&agent(own, "claude", conversation), &l)
            .expect("begun");
        work(own.path());
        turns.end(Some(conversation), &l).expect("ended");
    }

    fn window(own: &Own) -> TurnsApp {
        let titles: Titles = Arc::new(|wanted| {
            let all = [("c1", "Fix the login"), ("c2", "Write notes")];
            all.iter()
                .filter(|(id, _)| wanted.contains(*id))
                .map(|(id, t)| ((*id).to_owned(), (*t).to_owned()))
                .collect()
        });
        let live = Live(Turns::open(&state(own), own).expect("opened"), 7);
        TurnsApp::with(
            "project".into(),
            own.path().to_owned(),
            7,
            Arc::new(live),
            Some(titles),
            true,
        )
    }

    fn render(a: &mut TurnsApp) -> String {
        let area = TuiRect::new(0, 0, W, H);
        let mut buf = Buffer::empty(area);
        a.render(area, &mut buf, &Theme::default());
        let mut out = String::new();
        for y in 0..H {
            let row: String = (0..W)
                .map(|x| buf.cell((x, y)).map_or(" ", |c| c.symbol()))
                .collect();
            out.push_str(row.trim_end());
            out.push('\n');
        }
        // The hour is another one each time.
        let clock = regex::Regex::new(r"\b\d\d:\d\d\b").expect("valid");
        clock.replace_all(&out, "14:32").into_owned()
    }

    fn press(a: &mut TurnsApp, keys: &str) {
        for c in keys.chars() {
            a.handle_key(KeyEvent::ch(c));
        }
    }

    fn read(own: &Own, name: &str) -> Option<String> {
        std::fs::read_to_string(own.path().join(name)).ok()
    }

    /// A project with two turns: one changed, deleted and made a file, the
    /// next wrote one.
    fn two_turns() -> (tempfile::TempDir, Own) {
        let (dir, own) = repo();
        write(own.path(), "login.rs", "fn login() {}\n");
        write(own.path(), "old.rs", "fn old() {}\n");
        git(own.path(), &["add", "-A"]);
        git(own.path(), &["commit", "-q", "-m", "two files"]);
        turn(&own, "c1", |top| {
            write(top, "login.rs", "fn login() { check() }\n");
            write(top, "new.rs", "fn new() {}\n");
            std::fs::remove_file(top.join("old.rs")).expect("removed");
        });
        turn(&own, "c2", |top| write(top, "notes.md", "# Notes\n"));
        (dir, own)
    }

    #[test]
    fn a_turn_is_taken_back_after_the_question_and_that_can_be_undone() {
        let (_dir, own) = two_turns();
        let mut a = window(&own);
        press(&mut a, "j");
        insta::assert_snapshot!("undo-window", render(&mut a));
        press(&mut a, "u");
        insta::assert_snapshot!("undo-question", render(&mut a));
        assert_eq!(read(&own, "old.rs"), None, "nothing before the answer");
        // No other key is a yes.
        a.handle_key(KeyEvent::plain(KeyCode::Enter));
        press(&mut a, "n");
        assert!(a.plan.is_none());
        assert_eq!(read(&own, "old.rs"), None);
        press(&mut a, "uy");
        assert_eq!(read(&own, "old.rs").as_deref(), Some("fn old() {}\n"));
        assert_eq!(read(&own, "login.rs").as_deref(), Some("fn login() {}\n"));
        assert_eq!(read(&own, "new.rs"), None);
        assert_eq!(read(&own, "notes.md").as_deref(), Some("# Notes\n"));
        assert!(render(&mut a).contains("Took back 3 files"));
        // The undo is the last turn now.
        assert!(a.turn().is_some_and(|t| t.undoes.is_some()));
        press(&mut a, "uy");
        assert_eq!(read(&own, "old.rs"), None);
        assert_eq!(read(&own, "new.rs").as_deref(), Some("fn new() {}\n"));
    }

    #[test]
    fn one_file_of_a_turn_with_its_diff() {
        let (_dir, own) = two_turns();
        let mut a = window(&own);
        press(&mut a, "j");
        a.handle_key(KeyEvent::plain(KeyCode::Enter));
        a.handle_key(KeyEvent::plain(KeyCode::Enter));
        assert_eq!(a.focus, Focus::Diff);
        insta::assert_snapshot!("undo-diff", render(&mut a));
        press(&mut a, "uy");
        assert_eq!(read(&own, "login.rs").as_deref(), Some("fn login() {}\n"));
        assert_eq!(read(&own, "old.rs"), None, "only that file");
        assert!(read(&own, "new.rs").is_some());
    }

    /// What was changed since stays, unless the user says so.
    #[test]
    fn a_file_changed_since_stays_unless_named() {
        let (_dir, own) = two_turns();
        write(own.path(), "new.rs", "mine\n");
        let mut a = window(&own);
        press(&mut a, "ju");
        let screen = render(&mut a);
        assert!(
            screen.contains("new.rs  stays: changed after the turn")
                && screen.contains("Also the 1 changed since"),
            "{screen}"
        );
        press(&mut a, "y");
        assert_eq!(read(&own, "new.rs").as_deref(), Some("mine\n"));
        assert!(read(&own, "old.rs").is_some());
        // The first turn is the third in the list by now.
        press(&mut a, "jjua");
        assert_eq!(read(&own, "new.rs"), None);
        // Also that is kept.
        press(&mut a, "uy");
        assert_eq!(read(&own, "new.rs").as_deref(), Some("mine\n"));
    }

    #[test]
    fn a_turn_under_way_says_so() {
        let (_dir, own) = two_turns();
        let turns = Turns::open(&state(&own), &own).expect("opened");
        turns
            .begin(&agent(&own, "codex", "c3"), &Limits::default())
            .expect("begun");
        write(own.path(), "half.rs", "fn half(\n");
        let mut a = window(&own);
        let screen = render(&mut a);
        assert!(screen.contains("codex works  1 file +1 -0"), "{screen}");
        press(&mut a, "ju");
        assert!(render(&mut a).contains("codex is working here now"));
    }

    /// What was asked for on a thread has come.
    fn wait(a: &mut TurnsApp) {
        for _ in 0..3000 {
            a.catch_up();
            if !a.busy() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("no answer");
    }

    /// The plan takes a moment, and the user goes on looking: what is asked is
    /// what a yes does.
    #[test]
    fn the_question_is_about_the_turn_it_takes_back() {
        let (_dir, own) = repo();
        turn(&own, "c1", |top| write(top, "claude.txt", "claude\n"));
        let turns = Turns::open(&state(&own), &own).expect("opened");
        let l = Limits::default();
        turns.begin(&agent(&own, "codex", "x1"), &l).expect("begun");
        write(own.path(), "codex.txt", "codex\n");
        git(own.path(), &["add", "codex.txt"]);
        git(own.path(), &["commit", "-q", "-m", "codex"]);
        turns.end(Some("x1"), &l).expect("ended");
        let mut a = window(&own);
        a.inline = false;
        // Pressed on another one too: there is one question at a time.
        press(&mut a, "uju");
        assert_eq!((a.selected, a.pending), (1, 1));
        wait(&mut a);
        let screen = render(&mut a);
        assert!(screen.contains("Take back codex's turn"), "{screen}");
        assert!(
            screen.contains("The commits made in this turn stay"),
            "{screen}"
        );
        assert_eq!(a.selected, 0, "it is the one that is selected");
        press(&mut a, "y");
        wait(&mut a);
        assert_eq!(read(&own, "codex.txt"), None);
        assert!(read(&own, "claude.txt").is_some());
        // A new turn comes in at the top meanwhile.
        press(&mut a, "u");
        turns.begin(&agent(&own, "gemini", "g"), &l).expect("begun");
        write(own.path(), "gemini.txt", "gemini\n");
        a.look();
        wait(&mut a);
        let screen = render(&mut a);
        assert!(screen.contains("gemini works"), "{screen}");
        assert!(screen.contains("Take back the undo of"), "{screen}");
        assert_eq!(a.turn().map(|t| t.undoes.is_some()), Some(true));
    }

    /// Why the last turn is not in the list, and none that is too old.
    #[test]
    fn what_was_not_kept_is_said_and_old_turns_are_not_shown() {
        let (_dir, own) = two_turns();
        let turns = Turns::open(&state(&own), &own).expect("opened");
        let none = Limits {
            time: Some(Duration::ZERO),
            ..Limits::default()
        };
        let codex = agent(&own, "codex", "x1");
        turns.begin(&codex, &none).expect_err("no time");
        let mut a = window(&own);
        insta::assert_snapshot!("undo-not-kept", render(&mut a));
        a.source = Arc::new(Live(turns, 0));
        a.look();
        let screen = render(&mut a);
        assert!(screen.contains("No turn kept here."), "{screen}");
        assert!(!screen.contains("codex"), "{screen}");
    }

    /// `bin` is only said of a binary file.
    #[test]
    fn lines_that_were_not_counted_are_not_said() {
        let (_dir, own) = two_turns();
        let mut a = window(&own);
        render(&mut a);
        let mut turn = a.turn().cloned().expect("a turn");
        assert!(a.turn_row(&turn).contains(" +"), "{}", a.turn_row(&turn));
        for f in &mut turn.files {
            (f.added, f.removed) = (None, None);
            assert_eq!(counts(f), "bin");
            f.uncounted = true;
            assert_eq!(counts(f), "");
        }
        assert!(!a.turn_row(&turn).contains(" +"), "{}", a.turn_row(&turn));
    }

    #[test]
    fn a_folder_without_turns_says_when_they_are_kept() {
        let (_dir, own) = repo();
        let mut a = window(&own);
        insta::assert_snapshot!("undo-empty", render(&mut a));
        press(&mut a, "uyajR");
        assert!(a.plan.is_none() && !a.undoing);
    }
}
