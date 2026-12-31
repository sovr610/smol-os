// SPDX-License-Identifier: GPL-3.0-or-later
//! The command center window (D-093): four tabs (Overview, AI, System,
//! History), every action a button and a key.
//!
//! The data comes from a [`Gather`] on the window's own thread, asked
//! every two seconds while the window is on screen (the desktop gives
//! hidden windows no timers, D-028), and from the list of agents
//! ([`termos_core::agents`]), read on the server loop, which wakes the
//! window when it changes. Actions that change things outside the window
//! (ending a process, closing a pane) ask first.
//!
//! An agent's question is answered here only as it stands on the screen: all
//! of it can be read, the answer names it, and it was there for a moment
//! before the key or the click ([`Calm`]). The list of agents itself is in
//! [`crate::list`].

use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ratatui_core::buffer::Buffer;
use ratatui_core::layout::Rect as TuiRect;
use ratatui_core::widgets::Widget;
use termos_core::agents::{Agents, Answer, Asks, Calm, Key, Place, QuestionId, Reader, Row, State};
use termos_core::app::{App, AppEffect, AppImage, AppWaker, new_image_key, tui_style};
use termos_core::ids::PaneId;
use termos_core::input::{KeyCode, KeyEvent, MouseButton, MouseEvent, MouseKind};
use termos_core::widgets::{LineChart, Meter, Series, Sparkline};
use termos_render::cell::{Attrs, Style};
use termos_render::color::Color;
use termos_render::graphics::Picture;
use termos_render::graphics::chart::{ChartSeries, area_chart};
use termos_render::grid::Rect;
use termos_render::icons::Icon;
use termos_render::theme::Theme;
use unicode_width::UnicodeWidthStr;

use crate::background::{Background, Look, Sessions};
use crate::data::{Done, Gather, Job, Range, Snapshot, answer};
use crate::list::{List, answers, asked, called, count, sign, way_to};

/// How often the window refreshes while on screen.
const REFRESH: Duration = Duration::from_secs(2);
/// How often it reads the history again.
const HISTORY_REFRESH: Duration = Duration::from_secs(30);

/// How far PageUp and PageDown go.
const PAGE: isize = 10;

/// The most lines of a question in the Overview.
const FEW_LINES: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Overview,
    Ai,
    System,
    History,
}

impl Tab {
    const ALL: [Tab; 4] = [Tab::Overview, Tab::Ai, Tab::System, Tab::History];

    fn label(self) -> &'static str {
        match self {
            Tab::Overview => "Overview",
            Tab::Ai => "AI",
            Tab::System => "System",
            Tab::History => "History",
        }
    }
}

/// What a click on a region does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Button {
    Tab(Tab),
    Range(Range),
    Refresh,
    /// Choose an agent.
    Pick(Key),
    /// An agent's question on its own, and back.
    Show(Key, QuestionId),
    Back,
    Answer(QuestionId, Answer),
    Stop(Key),
    /// Show an agent that has no terminal in one.
    Attach(Key),
    /// Select a process row.
    Process(usize),
    End,
    Go(Place),
    Close(u64, String),
    Yes,
    No,
    /// Run a desktop command (open a window).
    Command(String),
}

/// The CPU history's picture, made again only when it changes.
#[derive(Debug, Clone)]
struct Chart {
    taken: i64,
    size: (u16, u16),
    key: u64,
    picture: Arc<Picture>,
}

/// A button that does something to an agent, and where it is.
type Spot = (TuiRect, Button);

/// An action waiting for "yes".
#[derive(Debug, Clone, PartialEq, Eq)]
enum Confirm {
    End { pid: u32, name: String },
    Close { id: u64, name: String },
}

/// The command center.
pub struct CommandCenter {
    tab: Tab,
    range: Range,
    snap: Snapshot,
    /// The first snapshot has arrived.
    loaded: bool,
    agents: Reader,
    list: List,
    background: Background,
    /// The background was looked at, since the window was first drawn.
    looked: bool,
    /// Something lies over a part of the window.
    covered: bool,
    /// The buttons that do something, and since when each is where it is.
    spots: Vec<(Spot, Calm)>,
    /// What the keys are for: the first question on the screen with buttons,
    /// and the chosen agent.
    asked: Option<QuestionId>,
    chosen: Option<Key>,
    /// Since those came up, or the keys to this window.
    calm: Calm,
    jobs: Option<Sender<Job>>,
    done: Receiver<Done>,
    waker: Arc<Mutex<Option<AppWaker>>>,
    next: Option<Instant>,
    history_read: Option<Instant>,
    message: Option<(String, bool)>,
    confirm: Option<Confirm>,
    /// The selected process (System) and the first one shown.
    process: usize,
    process_top: usize,
    buttons: Vec<(TuiRect, Button)>,
    images: Vec<AppImage>,
    chart: Option<Chart>,
    /// Times are shown in it (the system's; tests use UTC).
    tz: jiff::tz::TimeZone,
}

impl std::fmt::Debug for CommandCenter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CommandCenter")
            .field("tab", &self.tab)
            .finish_non_exhaustive()
    }
}

/// Makes the data source, on the window's own thread.
pub type MakeGather = Box<dyn FnOnce() -> Box<dyn Gather> + Send>;

impl CommandCenter {
    /// Opens the window; the source `make` makes runs on a thread of its
    /// own.
    pub fn open(make: MakeGather, agents: &Agents) -> Self {
        let (job_tx, job_rx) = channel::<Job>();
        let (done_tx, done_rx) = channel::<Done>();
        let waker: Arc<Mutex<Option<AppWaker>>> = Arc::new(Mutex::new(None));
        let w = Arc::clone(&waker);
        let spawned = std::thread::Builder::new()
            .name("command-center".into())
            .spawn(move || {
                let mut gather = make();
                // Ends when the window (the sender) goes.
                while let Ok(job) = job_rx.recv() {
                    if done_tx.send(answer(gather.as_mut(), job)).is_err() {
                        return;
                    }
                    if let Some(w) = w.lock().ok().and_then(|w| w.clone()) {
                        w.wake();
                    }
                }
            });
        let (jobs, message) = match spawned {
            Ok(_) => (Some(job_tx), None),
            Err(e) => (None, Some((format!("cannot start: {e}"), true))),
        };
        let range = Range::Day;
        Self {
            tab: Tab::Overview,
            range,
            snap: Snapshot::empty(range),
            loaded: false,
            agents: agents.reader(),
            list: List::default(),
            background: Background::new(agents, None),
            looked: false,
            covered: false,
            spots: Vec::new(),
            asked: None,
            chosen: None,
            calm: Calm::starts(Instant::now()),
            jobs,
            done: done_rx,
            waker,
            // The first look as soon as the window is on screen.
            next: Some(Instant::now()),
            history_read: None,
            message,
            confirm: None,
            process: 0,
            process_top: 0,
            buttons: Vec::new(),
            images: Vec::new(),
            chart: None,
            tz: jiff::tz::TimeZone::system(),
        }
    }

    /// Shows times in `tz` (tests: UTC, so snapshots do not depend on
    /// the machine's zone).
    #[must_use]
    pub fn with_time_zone(mut self, tz: jiff::tz::TimeZone) -> Self {
        self.tz = tz;
        self
    }

    /// Lists Claude Code's sessions in the background too.
    #[must_use]
    pub fn with_sessions(mut self, sessions: Arc<dyn Sessions>) -> Self {
        self.background = Background::new(self.agents.agents(), Some(sessions));
        self
    }

    fn send(&mut self, job: Job) {
        if let Some(tx) = &self.jobs
            && tx.send(job).is_err()
        {
            self.jobs = None;
        }
    }

    fn refresh(&mut self, now: Instant, history: bool) {
        let journal = history
            || self
                .history_read
                .is_none_or(|t| now.saturating_duration_since(t) >= HISTORY_REFRESH);
        if journal {
            self.history_read = Some(now);
        }
        self.send(Job::Refresh {
            range: self.range,
            journal,
        });
        self.next = Some(now + REFRESH);
    }

    fn take_done(&mut self) -> bool {
        let mut changed = false;
        loop {
            match self.done.try_recv() {
                Ok(Done::Snapshot(s)) => {
                    self.snap = *s;
                    self.loaded = true;
                    let n = self.processes().len();
                    if self.process >= n {
                        self.process = n.saturating_sub(1);
                    }
                    changed = true;
                }
                Ok(Done::Message(m, error)) => {
                    self.message = Some((m, error));
                    changed = true;
                    // Show what the action changed.
                    self.refresh(Instant::now(), false);
                }
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
            }
        }
        changed
    }

    fn processes(&self) -> &[termos_hw::ProcessSample] {
        self.snap.sample.as_ref().map_or(&[], |s| &s.processes)
    }

    fn press(&mut self, button: Button) -> AppEffect {
        match button {
            Button::Tab(t) => self.tab = t,
            Button::Range(r) => {
                self.range = r;
                self.refresh(Instant::now(), true);
            }
            Button::Refresh => {
                self.background.look();
                self.refresh(Instant::now(), true);
            }
            Button::Pick(key) => self.list.pick(key),
            Button::Show(key, id) => {
                self.tab = Tab::Ai;
                self.list.open(key, id);
            }
            Button::Back => self.list.close(),
            Button::Attach(key) => {
                let rows = self.agents.rows();
                let row = rows.iter().find(|r| r.key == key);
                let cwd = row.and_then(|r| r.folder.clone());
                match row.and_then(|r| self.background.attach(r)) {
                    Some(argv) => self.send(Job::OpenPane { argv, cwd }),
                    None => self.message = Some(("it cannot be shown".into(), true)),
                }
            }
            Button::Answer(id, answer) => {
                let sent = self.agents.agents().answer(id, answer);
                // On to the next one that asks.
                self.list.unpick();
                self.message = Some(match (sent, answer) {
                    (Ok(()), Answer::Allow) => ("your yes is sent".into(), false),
                    (Ok(()), Answer::Always) => {
                        let text = "your yes is sent, for later too (termos agent hosts)";
                        (text.into(), false)
                    }
                    (Ok(()), Answer::Deny) => ("your no is sent".into(), false),
                    (Err(_), _) => (
                        "that question is no longer open: nothing was answered".into(),
                        true,
                    ),
                });
            }
            Button::Stop(key) => {
                self.message = Some(match self.agents.agents().stop(key) {
                    Ok(()) => ("told it to stop".into(), false),
                    Err(_) => ("there is nothing to stop any more".into(), true),
                });
            }
            Button::Process(i) => self.process = i,
            Button::End => {
                if let Some(p) = self.processes().get(self.process) {
                    self.confirm = Some(Confirm::End {
                        pid: p.pid,
                        name: p.name.clone(),
                    });
                }
            }
            Button::Go(place) => return AppEffect::GoTo(place),
            Button::Close(id, name) => self.confirm = Some(Confirm::Close { id, name }),
            Button::Yes => match self.confirm.take() {
                Some(Confirm::End { pid, name }) => self.send(Job::EndProcess { pid, name }),
                Some(Confirm::Close { id, .. }) => self.send(Job::ClosePane(id)),
                None => {}
            },
            Button::No => self.confirm = None,
            Button::Command(c) => return AppEffect::Command(c),
        }
        AppEffect::Redraw
    }

    /// Whether this button, and this window, have been there long enough for
    /// a click to be meant.
    fn is_steady(&self, spot: &Spot) -> bool {
        let now = Instant::now();
        let there = self.spots.iter().any(|(s, c)| s == spot && c.is_calm(now));
        there && self.calm.is_calm(now)
    }

    fn too_soon(&mut self) -> AppEffect {
        let text = "that has just come up: read it, then press again";
        self.message = Some((text.into(), false));
        AppEffect::Redraw
    }

    /// The key for `answer`: for the first question on the screen that can
    /// be answered. `calm`: it was there before the keys that came last.
    fn answer_key(&mut self, answer: Answer, calm: bool) -> AppEffect {
        let shown = self.asked.filter(|id| {
            let button = Button::Answer(*id, answer);
            self.spots.iter().any(|((_, b), _)| *b == button)
        });
        let Some(id) = shown else {
            let asks = |r: &Row| r.state == State::Asks;
            let text = if self.agents.rows().iter().any(asks) {
                "no question that can be answered so is on the screen"
            } else {
                "no agent is waiting for an answer"
            };
            self.message = Some((text.into(), false));
            return AppEffect::Redraw;
        };
        if calm {
            self.press(Button::Answer(id, answer))
        } else {
            self.too_soon()
        }
    }

    fn go(&mut self, by: isize) -> AppEffect {
        self.list.go(by);
        AppEffect::Redraw
    }

    /// A key that does something to the chosen agent: what its button does,
    /// when it is there. Who types a sentence did not mean it.
    fn agent_key(&mut self, is_it: impl Fn(&Button) -> bool, calm: bool) -> AppEffect {
        let button = self.buttons.iter().map(|(_, b)| b).find(|b| is_it(b));
        match button.cloned() {
            Some(_) if !calm => self.too_soon(),
            Some(b) => self.press(b),
            None => AppEffect::None,
        }
    }

    /// Remembers what can be done to agents after a draw: a button that is
    /// where it was keeps its time.
    fn note_spots(&mut self, now: Instant) {
        let acts =
            |b: &Button| matches!(b, Button::Answer(..) | Button::Stop(_) | Button::Attach(_));
        let spots: Vec<Spot> = self
            .buttons
            .iter()
            .filter(|(_, b)| acts(b))
            .cloned()
            .collect();
        let asked = spots.iter().find_map(|(_, b)| match b {
            Button::Answer(id, _) => Some(*id),
            _ => None,
        });
        let chosen = self.list.chosen().map(|r| r.key);
        let chosen = chosen.filter(|_| self.tab == Tab::Ai);
        if (asked, chosen) != (self.asked, self.chosen) {
            (self.asked, self.chosen) = (asked, chosen);
            self.calm = Calm::starts(now);
        }
        let before = std::mem::take(&mut self.spots);
        self.spots = spots
            .into_iter()
            .map(|s| {
                let calm = before.iter().find(|(old, _)| *old == s).map(|(_, c)| *c);
                (s, calm.unwrap_or(Calm::starts(now)))
            })
            .collect();
    }
}

// ---------------------------------------------------------------------
// Drawing

/// Whether the question that a key answers, the first one, is about an address.
fn is_about_an_address(buttons: &[(TuiRect, Button)]) -> bool {
    let of = |(_, b): &(TuiRect, Button)| match b {
        Button::Answer(id, a) => Some((*id, *a)),
        _ => None,
    };
    let first = buttons.iter().find_map(of);
    let always = first.map(|(id, _)| (id, Answer::Always));
    first.is_some() && buttons.iter().any(|b| of(b) == always)
}

/// Draws into the buffer and remembers where the buttons are (`B`: what
/// a button does).
pub(crate) struct Ui<'a, B> {
    pub(crate) buf: &'a mut Buffer,
    pub(crate) theme: &'a Theme,
    pub(crate) buttons: &'a mut Vec<(TuiRect, B)>,
    pub(crate) area: TuiRect,
}

pub(crate) fn width(s: &str) -> u16 {
    u16::try_from(UnicodeWidthStr::width(s)).unwrap_or(u16::MAX)
}

/// `s` cut to `max` columns (with `…`).
pub(crate) fn fit(s: &str, max: u16) -> String {
    if width(s) <= max {
        return s.to_owned();
    }
    let mut out = String::new();
    let mut w = 0;
    for ch in s.chars() {
        let cw = width(ch.encode_utf8(&mut [0; 4]));
        if w + cw + 1 > max {
            break;
        }
        out.push(ch);
        w += cw;
    }
    out.push('…');
    out
}

pub fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "K", "M", "G", "T"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{n}{}", UNITS[0])
    } else if v < 10.0 {
        format!("{v:.1}{}", UNITS[u])
    } else {
        format!("{v:.0}{}", UNITS[u])
    }
}

/// A series from the first bucket that has a value (before it, TermOS was
/// not running or not sampling: not zero), gaps as zero.
fn series(values: &[Option<f32>]) -> Vec<f64> {
    let first = values
        .iter()
        .position(Option::is_some)
        .unwrap_or(values.len());
    values[first..]
        .iter()
        .map(|v| f64::from(v.unwrap_or(0.0)))
        .collect()
}

/// `data` stretched to `n` points, each repeated, so a chart that draws
/// one point per column fills its width with the whole range. `full`:
/// the range's whole length (a series trimmed at the start keeps its
/// place at the right).
fn stretch(data: &[f64], full: usize, n: usize) -> Vec<f64> {
    if data.is_empty() || full == 0 || n == 0 {
        return Vec::new();
    }
    let keep = n * data.len() / full;
    (0..keep)
        .map(|i| data[(i * data.len() / keep.max(1)).min(data.len() - 1)])
        .collect()
}

pub(crate) fn tokens(n: u64) -> String {
    match n {
        0..1_000 => n.to_string(),
        1_000..1_000_000 => format!("{:.1}k", n as f64 / 1_000.0),
        _ => format!("{:.1}M", n as f64 / 1_000_000.0),
    }
}

pub(crate) fn dollars(c: Option<f64>) -> String {
    c.map_or_else(|| "–".to_owned(), |c| format!("${c:.2}"))
}

impl<B> Ui<'_, B> {
    /// What is drawn over a button takes its click area away: a click must
    /// not press what cannot be seen.
    fn cover(&mut self, rect: TuiRect) {
        self.buttons.retain(|(r, _)| !r.intersects(rect));
    }

    pub(crate) fn text(&mut self, x: u16, y: u16, s: &str, style: Style) -> u16 {
        if y >= self.area.bottom() || x >= self.area.right() {
            return x;
        }
        let room = self.area.right() - x;
        let shown = fit(s, room);
        self.cover(TuiRect::new(x, y, width(&shown), 1));
        self.buf.set_string(x, y, &shown, tui_style(style));
        x + width(&shown)
    }

    pub(crate) fn fg(&self, c: Color) -> Style {
        Style::new().fg(c)
    }

    pub(crate) fn muted(&self) -> Style {
        self.fg(self.theme.colors.muted)
    }

    pub(crate) fn heading(&mut self, x: u16, y: u16, s: &str) -> u16 {
        let style = self.fg(self.theme.colors.accent).attrs(Attrs::BOLD);
        self.text(x, y, s, style)
    }

    /// A clickable label: `[ label ]` in the panel's key style.
    pub(crate) fn button(&mut self, x: u16, y: u16, label: &str, button: B) -> u16 {
        let text = format!("[{label}]");
        let w = width(&text);
        if y >= self.area.bottom() || x + w > self.area.right() {
            return x;
        }
        let style = self.theme.overlay_key;
        self.cover(TuiRect::new(x, y, w, 1));
        self.buf.set_string(x, y, &text, tui_style(style));
        self.buttons.push((TuiRect::new(x, y, w, 1), button));
        x + w + 1
    }

    /// Buttons one after the other from `x`; one that does not fit any more
    /// goes to the next line, at `from`. Returns the line after them.
    pub(crate) fn flow(&mut self, x: u16, from: u16, y: u16, buttons: Vec<(&str, B)>) -> u16 {
        let (mut x, mut y) = (x, y);
        for (label, b) in buttons {
            if x > from && x + width(label) + 2 > self.area.right() {
                (x, y) = (from, y + 1);
            }
            x = self.button(x, y, label, b);
        }
        y + 1
    }

    pub(crate) fn meter(&mut self, rect: TuiRect, label: &str, ratio: f64, value: &str) {
        let rect = rect.intersection(self.area);
        if rect.is_empty() {
            return;
        }
        let c = &self.theme.colors;
        let fill = if ratio > 0.9 {
            c.error
        } else if ratio > 0.75 {
            c.warn
        } else {
            c.accent
        };
        Meter {
            ratio,
            label,
            value,
            label_width: 8,
            fill: tui_style(Style::new().fg(fill)),
            empty: tui_style(Style::new().fg(c.border)),
            text: tui_style(Style::new().fg(c.fg)),
            fill_at: None,
        }
        .render(rect, self.buf);
        self.cover(rect);
    }

    pub(crate) fn hline(&mut self, y: u16) {
        if y < self.area.bottom() {
            let line = "─".repeat(usize::from(self.area.width));
            let style = self.fg(self.theme.colors.border);
            self.buf.set_string(self.area.x, y, &line, tui_style(style));
        }
    }
}

impl CommandCenter {
    fn draw_tabs(&mut self, ui: &mut Ui<'_, Button>) {
        let mut x = ui.area.x + 1;
        let y = ui.area.y;
        for t in Tab::ALL {
            let label = format!(" {} ", t.label());
            let style = if t == self.tab {
                ui.theme.status_tab_active
            } else {
                ui.theme.status_tab
            };
            let w = width(&label);
            ui.buf.set_string(x, y, &label, tui_style(style));
            ui.buttons.push((TuiRect::new(x, y, w, 1), Button::Tab(t)));
            x += w + 1;
        }
        let when = if self.loaded {
            self.clock(self.snap.taken)
        } else {
            "reading…".to_owned()
        };
        let right = format!("↻ {when}");
        let rx = ui.area.right().saturating_sub(width(&right) + 1);
        if rx > x {
            let style = ui.muted();
            ui.text(rx, y, &right, style);
            ui.buttons
                .push((TuiRect::new(rx, y, width(&right), 1), Button::Refresh));
        }
        ui.hline(y + 1);
    }

    fn draw_footer(&mut self, ui: &mut Ui<'_, Button>) {
        let y = ui.area.bottom().saturating_sub(1);
        let x = ui.area.x + 1;
        if let Some(c) = &self.confirm {
            let q = match c {
                Confirm::End { pid, name } => format!("End process {pid} ({name})?"),
                Confirm::Close { id, name } => format!("Close pane %{id} ({name})?"),
            };
            let style = ui.fg(ui.theme.colors.warn).attrs(Attrs::BOLD);
            let x = ui.text(x, y, &q, style) + 1;
            let x = ui.button(x, y, "Yes  y", Button::Yes);
            ui.button(x, y, "No  n", Button::No);
            return;
        }
        if let Some((m, error)) = &self.message {
            let c = if *error {
                ui.theme.colors.error
            } else {
                ui.theme.colors.fg
            };
            let style = ui.fg(c);
            ui.text(x, y, m, style);
            return;
        }
        let hints = match self.tab {
            Tab::Overview | Tab::Ai if is_about_an_address(ui.buttons) => {
                "a this window · w always here · d no"
            }
            Tab::Overview => "1-4 tabs · a allow · d deny · r refresh · q close",
            Tab::Ai if self.list.is_opened() => "↑↓ read · a allow · d deny · Esc back",
            Tab::Ai if ui.area.width < 62 => "↑↓ · a allow · d deny · Enter go",
            Tab::Ai => "↑↓ choose · a allow · d deny · Enter go · v review · s stop",
            Tab::System => "1-4 tabs · ↑↓ select · e end process · r refresh · q close",
            Tab::History => "1-4 tabs · [ ] range · r refresh · q close",
        };
        let style = ui.muted();
        ui.text(x, y, hints, style);
    }

    fn draw_overview(&mut self, ui: &mut Ui<'_, Button>, body: TuiRect) {
        let whole = ui.area;
        // Side by side, or one below the other where that is too narrow.
        let beside = body.width >= 64;
        let half = if beside { body.width / 2 } else { body.width };
        let left = TuiRect::new(body.x + 1, body.y, half.saturating_sub(2), body.height);
        // Each in its own columns: nothing reaches into the other's.
        ui.area = left;
        // AI
        let mut y = left.y;
        ui.heading(left.x, y, "AI");
        y += 1;
        let rows = self.agents.rows();
        let asking: Vec<&Row> = rows.iter().filter(|r| r.state == State::Asks).collect();
        let fgs = ui.fg(ui.theme.colors.fg);
        let said = match rows.len() {
            0 => "none".to_owned(),
            _ => count(&rows),
        };
        ui.text(left.x, y, &format!("Agents     {said}"), fgs);
        y += 1;
        for r in asking.iter().take(3) {
            y = self.draw_asking(ui, left.x + 2, y, r);
        }
        let h = &self.snap.history;
        ui.text(
            left.x,
            y,
            &format!(
                "{:<11}{} tokens · {}",
                self.range.label(),
                tokens(h.total_tokens()),
                dollars(h.total_cost())
            ),
            fgs,
        );
        y += 1;
        let calls: u64 = h.decisions.values().sum();
        ui.text(
            left.x,
            y,
            &format!("Tool calls {calls} ({} refused)", h.refused()),
            fgs,
        );
        y += 1;
        let audit = &self.snap.audit;
        let (text, c) = if audit.broken.is_empty() {
            (
                format!("Audit      {} logs, all verified", audit.logs),
                ui.theme.colors.fg,
            )
        } else {
            (
                format!("Audit      {} broken of {}", audit.broken.len(), audit.logs),
                ui.theme.colors.error,
            )
        };
        let style = ui.fg(c);
        ui.text(left.x, y, &text, style);
        y += 1;
        let m = &self.snap.models;
        ui.text(
            left.x,
            y,
            &format!(
                "Models     {} installed · router {}",
                m.installed.len(),
                if m.router.is_some() { "running" } else { "off" }
            ),
            fgs,
        );
        y += 1;
        // System
        let right = if beside {
            TuiRect::new(
                body.x + half + 1,
                body.y,
                body.width - half - 2,
                body.height,
            )
        } else {
            let at = (y + 1).min(body.bottom());
            TuiRect::new(left.x, at, left.width, body.bottom() - at)
        };
        ui.area = right;
        let below = y;
        let mut y = right.y;
        ui.heading(right.x, y, "System");
        y += 1;
        if let Some(s) = self.snap.sample.clone() {
            ui.meter(
                TuiRect::new(right.x, y, right.width, 1),
                "CPU",
                f64::from(s.cpu.total) / 100.0,
                &format!("{:>3.0}%", s.cpu.total),
            );
            y += 1;
            let m = s.memory;
            let r = if m.total > 0 {
                m.used as f64 / m.total as f64
            } else {
                0.0
            };
            ui.meter(
                TuiRect::new(right.x, y, right.width, 1),
                "Memory",
                r,
                &format!("{}/{}", human_bytes(m.used), human_bytes(m.total)),
            );
            y += 1;
            ui.text(
                right.x,
                y,
                &format!(
                    "Network ↓ {}/s ↑ {}/s",
                    human_bytes(s.net.rx_per_sec),
                    human_bytes(s.net.tx_per_sec)
                ),
                fgs,
            );
            y += 1;
            let busiest: Vec<String> = s
                .processes
                .iter()
                .take(3)
                .map(|p| format!("{} {:.0}%", p.name, p.cpu))
                .collect();
            ui.text(right.x, y, &format!("Busiest {}", busiest.join(" · ")), fgs);
            y += 1;
        }
        let clients: u64 = self.snap.sessions.iter().map(|s| s.clients).sum();
        let text = match &self.snap.control_error {
            Some(e) => format!("Sessions ({e})"),
            None => format!(
                "Sessions {} · panes {} · terminals attached {clients}",
                self.snap.sessions.len(),
                self.snap.panes.len()
            ),
        };
        ui.text(right.x, y, &text, fgs);
        ui.area = whole;
        // The history at the bottom, filling what is left.
        let below = if beside { below } else { y + 1 };
        let chart_y = (left.y + 9).max(below + 1);
        if chart_y + 4 < body.bottom() {
            let x = body.x + 1;
            ui.heading(x, chart_y, &format!("Last {}", self.range.label()));
            let w = body.width.saturating_sub(14);
            let n = h.cpu.len();
            let rows = body.bottom().saturating_sub(chart_y + 1);
            let cpu_rows = (rows * 2 / 3).max(2);
            let muted = ui.muted();
            ui.text(x, chart_y + 1, "CPU %", muted);
            let cpu = series(&h.cpu);
            let cpu = stretch(&cpu, n, usize::from(w) * 2);
            let s = [Series {
                data: &cpu,
                style: tui_style(Style::new().fg(ui.theme.colors.accent)),
            }];
            LineChart {
                series: &s,
                max: Some(100.0),
                labels: None,
                label_style: tui_style(muted),
            }
            .render(TuiRect::new(x + 12, chart_y + 1, w, cpu_rows), ui.buf);
            let ty = chart_y + 1 + cpu_rows;
            if ty < body.bottom() {
                ui.text(x, ty, "Tokens", muted);
                let toks: Vec<f64> = h.tokens.iter().map(|t| *t as f64).collect();
                let toks = stretch(&toks, n, usize::from(w));
                Sparkline {
                    data: &toks,
                    max: None,
                    style: tui_style(Style::new().fg(ui.theme.colors.warn)),
                }
                .render(
                    TuiRect::new(x + 12, ty, w, body.bottom().saturating_sub(ty)),
                    ui.buf,
                );
            }
        }
    }

    /// An agent that asks, in the Overview: with its buttons when all of it is
    /// there, on one line where that is wide enough.
    fn draw_asking(&self, ui: &mut Ui<'_, Button>, x: u16, y: u16, r: &Row) -> u16 {
        let warn = ui.fg(ui.theme.colors.warn);
        let room = ui.area.right().saturating_sub(x);
        let who = format!("{} {}", sign(r.state, ui.theme.icons), called(r));
        let Some(q) = &r.question else {
            // It called in a way that has no question.
            let says = r.note.as_ref().map(|n| format!(": {}", n.text()));
            ui.text(x, y, &(who + &says.unwrap_or_default()), warn);
            return match way_to(r) {
                Some(way) => ui.flow(x, x, y + 1, vec![way]),
                None => y + 1,
            };
        };
        let lines = asked(q, false, room);
        let one_line = format!("{who}: {}", q.text());
        let short = width(&one_line).saturating_add(1);
        if lines.len() == 1 && q.can_answer() && !self.covered && short + 13 <= room {
            let at = ui.text(x, y, &one_line, warn) + 1;
            return ui.flow(at, x, y, answers(q));
        }
        ui.text(x, y, &format!("{who} asks"), warn);
        let left = usize::from(ui.area.bottom().saturating_sub(y + 2));
        // What helps to decide about an address is a part of it.
        let most = match q.kind() {
            Asks::Address => 3 * FEW_LINES,
            _ => FEW_LINES,
        };
        let few = most.min(left);
        let whole = lines.len() <= few;
        let mut y = y + 1;
        let shown = if whole { few } else { few.saturating_sub(1) };
        for line in lines.iter().take(shown) {
            ui.text(x, y, line, warn);
            y += 1;
        }
        let buttons = if whole && q.can_answer() && !self.covered {
            answers(q)
        } else if whole {
            way_to(r).into_iter().collect()
        } else {
            ui.text(x, y, "… (not all of it)", warn);
            y += 1;
            vec![("Show", Button::Show(r.key, q.id()))]
        };
        if buttons.is_empty() {
            return y;
        }
        ui.flow(x, x, y, buttons)
    }

    /// What is known of the sessions in the background: only as of the last
    /// look.
    fn background_line(&self) -> Option<String> {
        match self.background.last() {
            Look::Never => None,
            Look::Running => Some("Looking for sessions in the background…".to_owned()),
            Look::Done(when, failed) => {
                let mut text = format!("In the background: as of {} (r)", self.clock(when));
                if !failed.is_empty() {
                    text.push_str(&format!(" · no list from {}", failed.join(", ")));
                }
                Some(text)
            }
        }
    }

    /// The time of day of `at` (Unix seconds).
    fn clock(&self, at: i64) -> String {
        jiff::Timestamp::from_second(at).map_or_else(
            |_| String::new(),
            |t| {
                t.to_zoned_datetime(self.tz.clone())
                    .strftime("%H:%M:%S")
                    .to_string()
            },
        )
    }

    fn draw_ai(&mut self, ui: &mut Ui<'_, Button>, body: TuiRect) {
        let x = body.x + 1;
        let mut y = body.y;
        let fgs = ui.fg(ui.theme.colors.fg);
        let muted = ui.muted();
        let rows = self.agents.rows();
        let whole = ui.area;
        ui.area = TuiRect::new(x, body.y, body.width.saturating_sub(2), body.height);
        if self.list.draw_opened(ui, &rows, self.covered) {
            ui.area = whole;
            return;
        }
        // What else there is keeps some lines, as many as it needs at most.
        let most = (body.height * 3 / 5).max(body.height.saturating_sub(11));
        y = self.list.draw(ui, y, most, &rows, self.covered);
        if rows.is_empty() {
            ui.heading(x, y, "Agents");
            let nx = ui.text(x, y + 1, "No agent is running.", muted) + 1;
            let new = vec![
                ("New agent  n", Button::Command("agent.open".into())),
                ("Get started  g", Button::Command("start.open".into())),
            ];
            y = ui.flow(nx, x, y + 1, new);
        }
        if let Some(text) = self.background_line() {
            ui.text(x, y, &text, muted);
            y += 1;
        }
        ui.area = whole;
        y += 1;
        let h = self.snap.history.clone();
        ui.heading(x, y, &format!("Usage · last {}", self.range.label()));
        y += 1;
        if h.models.is_empty() {
            ui.text(x + 2, y, "No tokens used.", muted);
            y += 1;
        }
        for m in h.models.iter().take(5) {
            ui.text(
                x + 2,
                y,
                &format!(
                    "{:<36} {:>4} turns  in {:>7}  out {:>7}  {:>8}",
                    fit(&format!("{}/{}", m.provider, m.model), 36),
                    m.turns,
                    tokens(m.input),
                    tokens(m.output),
                    dollars(m.cost)
                ),
                fgs,
            );
            y += 1;
        }
        let decisions: Vec<String> = h
            .decisions
            .iter()
            .map(|(d, n)| format!("{d} {n}"))
            .collect();
        let tools: Vec<String> = h
            .tools
            .iter()
            .take(4)
            .map(|(t, n)| format!("{t} {n}"))
            .collect();
        ui.text(
            x,
            y,
            &format!(
                "Tool calls  {}",
                if decisions.is_empty() {
                    "none".to_owned()
                } else {
                    decisions.join(" · ")
                }
            ),
            fgs,
        );
        y += 1;
        if !tools.is_empty() {
            ui.text(x, y, &format!("Most used   {}", tools.join(" · ")), muted);
            y += 1;
        }
        let audit = self.snap.audit.clone();
        let (text, c) = if audit.broken.is_empty() {
            (
                format!("Audit       {} logs, every chain verified", audit.logs),
                ui.theme.colors.fg,
            )
        } else {
            (
                format!("Audit       broken chain: {}", audit.broken.join(", ")),
                ui.theme.colors.error,
            )
        };
        let style = ui.fg(c);
        let ax = ui.text(x, y, &text, style) + 1;
        ui.button(ax, y, "Open", Button::Command("audit.open".into()));
        y += 1;
        let m = self.snap.models.clone();
        let installed: Vec<String> = m
            .installed
            .iter()
            .take(3)
            .map(|(n, s)| format!("{n} {}", human_bytes(*s)))
            .collect();
        ui.text(
            x,
            y,
            &format!(
                "Models      router {} · {}",
                m.router.as_deref().unwrap_or("not running"),
                if installed.is_empty() {
                    "none installed".to_owned()
                } else {
                    installed.join(" · ")
                }
            ),
            fgs,
        );
        y += 1;
        let mcp: Vec<String> = self
            .snap
            .mcp
            .iter()
            .map(|(n, how)| format!("{n} ({how})"))
            .collect();
        ui.text(
            x,
            y,
            &format!(
                "MCP servers {}",
                if mcp.is_empty() {
                    "none configured".to_owned()
                } else {
                    mcp.join(" · ")
                }
            ),
            fgs,
        );
        y += 1;
        ui.text(x, y, "CLI agents", fgs);
        let mut bx = x + 12;
        for a in self.snap.external.clone() {
            let label = if a.running > 0 {
                format!("{} ({} open)", a.name, a.running)
            } else {
                a.name.clone()
            };
            bx = ui.button(
                bx,
                y,
                &label,
                Button::Command(format!("agent.external {}", a.name)),
            );
        }
    }

    fn draw_system(&mut self, ui: &mut Ui<'_, Button>, body: TuiRect) {
        let half = (body.width * 11 / 20).max(30).min(body.width);
        let left = TuiRect::new(body.x + 1, body.y, half.saturating_sub(2), body.height);
        let right = TuiRect::new(
            body.x + half + 1,
            body.y,
            body.width.saturating_sub(half + 2),
            body.height,
        );
        let fgs = ui.fg(ui.theme.colors.fg);
        let muted = ui.muted();
        let whole = ui.area;
        ui.area = left;
        // Processes.
        let mut y = left.y;
        let hx = ui.heading(left.x, y, "Processes (by CPU)") + 1;
        ui.button(hx, y, "End  e", Button::End);
        y += 1;
        // PID, CPU and memory keep their width; the name takes the rest.
        let name_w = usize::from(left.width.saturating_sub(7 + 2 + 7 + 8)).clamp(4, 30);
        ui.text(
            left.x,
            y,
            &format!(
                "{:>7}  {:<name_w$} {:>6} {:>7}",
                "PID", "NAME", "CPU", "MEM"
            ),
            muted,
        );
        y += 1;
        let rows = usize::from(left.bottom().saturating_sub(y));
        if self.process < self.process_top {
            self.process_top = self.process;
        } else if rows > 0 && self.process >= self.process_top + rows {
            self.process_top = self.process + 1 - rows;
        }
        let procs = self.processes().to_vec();
        for (i, p) in procs.iter().enumerate().skip(self.process_top).take(rows) {
            let line = format!(
                "{:>7}  {:<name_w$} {:>5.0}% {:>7}",
                p.pid,
                fit(&p.name, u16::try_from(name_w).unwrap_or(4)),
                p.cpu,
                human_bytes(p.memory)
            );
            let rect = TuiRect::new(left.x, y, left.width, 1);
            let style = if i == self.process {
                ui.theme.overlay_selected
            } else {
                fgs
            };
            ui.buf.set_style(rect, tui_style(style));
            ui.text(left.x, y, &line, style);
            ui.buttons.push((rect, Button::Process(i)));
            y += 1;
        }
        if procs.is_empty() {
            ui.text(left.x, y, "reading…", muted);
        }
        ui.area = right;
        // Sessions and panes.
        let mut y = right.y;
        ui.heading(right.x, y, "Sessions and panes");
        y += 1;
        if let Some(e) = &self.snap.control_error {
            let err = ui.fg(ui.theme.colors.error);
            ui.text(right.x, y, e, err);
            y += 1;
        }
        let sessions = self.snap.sessions.clone();
        let panes = self.snap.panes.clone();
        for s in &sessions {
            ui.text(
                right.x,
                y,
                &format!(
                    "{} · {} workspaces · {} attached",
                    s.name, s.workspaces, s.clients
                ),
                fgs,
            );
            y += 1;
            for p in panes.iter().filter(|p| p.session == s.name).take(6) {
                if y + 8 >= right.bottom() {
                    break;
                }
                let mark = if p.focused { "●" } else { " " };
                // The buttons at the right; the name in what is left.
                let bx = right.right().saturating_sub(13).max(right.x + 10);
                let room = bx.saturating_sub(right.x + 10);
                let line = format!("{mark} %{:<4} {}", p.id, fit(&p.name, room));
                ui.text(right.x + 1, y, &line, fgs);
                let place = Place {
                    session: p.session.clone(),
                    pane: PaneId(p.id),
                };
                let bx = ui.button(bx, y, "Go", Button::Go(place));
                ui.button(bx, y, "Close", Button::Close(p.id, p.name.clone()));
                y += 1;
            }
        }
        y += 1;
        // The machine.
        if let Some(s) = self.snap.sample.clone() {
            ui.heading(right.x, y, "Machine");
            y += 1;
            for d in s.disks.iter().take(2) {
                let used = d.total.saturating_sub(d.available);
                let r = if d.total > 0 {
                    used as f64 / d.total as f64
                } else {
                    0.0
                };
                ui.meter(
                    TuiRect::new(right.x, y, right.width, 1),
                    &fit(&d.mount, 8),
                    r,
                    &format!("{}/{}", human_bytes(used), human_bytes(d.total)),
                );
                y += 1;
            }
            let nx = ui.text(
                right.x,
                y,
                &format!(
                    "Network ↓ {}/s ↑ {}/s",
                    human_bytes(s.net.rx_per_sec),
                    human_bytes(s.net.tx_per_sec)
                ),
                fgs,
            ) + 1;
            ui.button(nx, y, "Network", Button::Command("network.open".into()));
            y += 1;
        }
        let vx = ui.text(right.x, y, &format!("TermOS {}", self.snap.version), fgs) + 1;
        let vx = ui.button(vx, y, "Updates", Button::Command("update.open".into()));
        ui.button(vx, y, "Monitor", Button::Command("monitor.open".into()));
        y += 2;
        // The log.
        let lx = ui.heading(right.x, y, "Log") + 1;
        if let Some(f) = self.snap.log_file.clone() {
            ui.button(
                lx,
                y,
                "Open",
                Button::Command(format!("file.edit {}", f.display())),
            );
        }
        y += 1;
        let room = usize::from(right.bottom().saturating_sub(y));
        let logs = self.snap.logs.clone();
        for line in logs.iter().rev().take(room).rev() {
            // Logs start with a long timestamp: the time is enough.
            let short = line.split_once('T').map_or(line.as_str(), |(_, rest)| {
                rest.get(..8).map_or(rest, |_| rest)
            });
            ui.text(right.x, y, short, muted);
            y += 1;
        }
        ui.area = whole;
    }

    fn draw_history(&mut self, ui: &mut Ui<'_, Button>, body: TuiRect) {
        let x = body.x + 1;
        let mut y = body.y;
        let mut bx = ui.heading(x, y, "Range") + 1;
        for r in Range::ALL {
            let label = if r == self.range {
                format!("● {}", r.label())
            } else {
                r.label().to_owned()
            };
            bx = ui.button(bx, y, &label, Button::Range(r));
        }
        y += 1;
        let h = self.snap.history.clone();
        let chart_h = (body.height / 4).clamp(3, 6);
        let w = body.width.saturating_sub(2);
        let muted = ui.muted();
        let fgs = ui.fg(ui.theme.colors.fg);
        // CPU and memory over time.
        ui.text(x, y, "CPU and memory (%)", fgs);
        y += 1;
        let n = h.cpu.len();
        let dots = usize::from(w.saturating_sub(4)) * 2;
        let cpu = stretch(&series(&h.cpu), n, dots);
        let mem = stretch(&series(&h.memory), n, dots);
        let lines = [
            Series {
                data: &mem,
                style: tui_style(Style::new().fg(ui.theme.colors.muted)),
            },
            Series {
                data: &cpu,
                style: tui_style(Style::new().fg(ui.theme.colors.accent)),
            },
        ];
        let chart = TuiRect::new(x, y, w, chart_h);
        LineChart {
            series: &lines,
            max: Some(100.0),
            labels: Some(("100", "0")),
            label_style: tui_style(muted),
        }
        .render(chart, ui.buf);
        self.chart_image(chart, &series(&h.cpu), ui.theme);
        y += chart_h + 1;
        // Tokens over time.
        ui.text(
            x,
            y,
            &format!(
                "Tokens: {} · cost {} · {} sessions",
                tokens(h.total_tokens()),
                dollars(h.total_cost()),
                h.sessions
            ),
            fgs,
        );
        y += 1;
        let toks: Vec<f64> = h.tokens.iter().map(|t| *t as f64).collect();
        let toks = stretch(&toks, toks.len(), usize::from(w));
        Sparkline {
            data: &toks,
            max: None,
            style: tui_style(Style::new().fg(ui.theme.colors.warn)),
        }
        .render(TuiRect::new(x, y, w, 2), ui.buf);
        y += 3;
        for m in h.models.iter().take(3) {
            ui.text(
                x,
                y,
                &format!(
                    "{:<36} {:>4} turns {:>8}",
                    fit(&format!("{}/{}", m.provider, m.model), 36),
                    m.turns,
                    dollars(m.cost)
                ),
                fgs,
            );
            y += 1;
        }
        let decisions: Vec<String> = h
            .decisions
            .iter()
            .map(|(d, n)| format!("{d} {n}"))
            .collect();
        if !decisions.is_empty() {
            ui.text(x, y, &format!("Tool calls: {}", decisions.join(" · ")), fgs);
            y += 1;
        }
        y += 1;
        ui.text(x, y, "Done from here", fgs);
        y += 1;
        if h.actions.is_empty() {
            ui.text(x + 2, y, "nothing yet", muted);
        }
        for (t, what) in &h.actions {
            if y >= body.bottom() {
                break;
            }
            let when = jiff::Timestamp::from_second(*t).map_or_else(
                |_| String::new(),
                |t| {
                    t.to_zoned_datetime(self.tz.clone())
                        .strftime("%a %H:%M")
                        .to_string()
                },
            );
            ui.text(x + 2, y, &format!("{when}  {what}"), muted);
            y += 1;
        }
    }

    /// The CPU history as a picture, for terminals that show pixels
    /// (D-090): the braille chart stays beneath for the others.
    fn chart_image(&mut self, chart: TuiRect, cpu: &[f64], theme: &Theme) {
        let label_w = 4.min(chart.width / 2);
        let plot = TuiRect::new(
            chart.x + label_w,
            chart.y,
            chart.width.saturating_sub(label_w),
            chart.height,
        );
        if plot.is_empty() || cpu.iter().all(|v| *v == 0.0) {
            return;
        }
        let size = (plot.width, plot.height);
        let fresh = self
            .chart
            .as_ref()
            .is_some_and(|c| c.taken == self.snap.taken && c.size == size);
        if !fresh {
            let cell = termos_render::graphics::DEFAULT_CELL;
            let Ok(p) = area_chart(
                &[ChartSeries {
                    data: cpu,
                    color: theme.rgb(theme.colors.accent),
                    fill: true,
                }],
                100.0,
                theme.rgb(theme.colors.border),
                u32::from(size.0) * cell.width,
                u32::from(size.1) * cell.height,
            ) else {
                return;
            };
            self.chart = Some(Chart {
                taken: self.snap.taken,
                size,
                key: new_image_key(),
                picture: Arc::new(p),
            });
        }
        if let Some(c) = &self.chart {
            self.images.push(AppImage {
                key: c.key,
                picture: Arc::clone(&c.picture),
                rect: Rect::new(plot.x, plot.y, plot.width, plot.height),
                upscale: true,
                scroll_top: 0,
                pixels_only: true,
            });
        }
    }
}

impl App for CommandCenter {
    fn reopen(&self) -> Option<String> {
        Some("center.open".to_owned())
    }

    fn title(&self) -> String {
        "Command center".into()
    }

    fn icon(&self) -> Icon {
        Icon::Center
    }

    fn busy(&self) -> bool {
        !self.loaded
    }

    fn catch_up(&mut self) {
        self.take_done();
    }

    fn focused(&mut self) {
        self.calm = Calm::starts(Instant::now());
    }

    fn covered(&mut self, covered: bool) {
        self.covered = covered;
    }

    fn set_waker(&mut self, waker: AppWaker) {
        self.agents.on_change(waker.clone());
        self.background.set_waker(waker.clone());
        if let Ok(mut w) = self.waker.lock() {
            *w = Some(waker);
        }
    }

    fn deadline(&self) -> Option<Instant> {
        self.next
    }

    fn on_timer(&mut self, now: Instant) -> AppEffect {
        self.refresh(now, false);
        AppEffect::None
    }

    fn handle_key(&mut self, key: KeyEvent) -> AppEffect {
        let calm = self.calm.key(Instant::now());
        // Ctrl-A is no `a`: it means something else elsewhere.
        if matches!(key.code, KeyCode::Char(_)) && !key.mods.is_empty() {
            return AppEffect::None;
        }
        if self.confirm.is_some() {
            return match key.code {
                KeyCode::Char('y') | KeyCode::Enter => self.press(Button::Yes),
                KeyCode::Char('n') | KeyCode::Esc => self.press(Button::No),
                _ => AppEffect::None,
            };
        }
        self.message = None;
        let in_list = self.tab == Tab::Ai;
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc if in_list && self.list.is_opened() => {
                self.press(Button::Back)
            }
            KeyCode::Char('q') | KeyCode::Esc => AppEffect::Close,
            KeyCode::Char(c @ '1'..='4') => {
                let i = usize::from(c as u8 - b'1');
                self.press(Button::Tab(Tab::ALL[i]))
            }
            KeyCode::Tab | KeyCode::Right => {
                let i = Tab::ALL.iter().position(|t| *t == self.tab).unwrap_or(0);
                self.press(Button::Tab(Tab::ALL[(i + 1) % Tab::ALL.len()]))
            }
            KeyCode::BackTab | KeyCode::Left => {
                let i = Tab::ALL.iter().position(|t| *t == self.tab).unwrap_or(0);
                self.press(Button::Tab(
                    Tab::ALL[(i + Tab::ALL.len() - 1) % Tab::ALL.len()],
                ))
            }
            KeyCode::Char('r') => self.press(Button::Refresh),
            KeyCode::Char('[') => {
                let i = Range::ALL
                    .iter()
                    .position(|r| *r == self.range)
                    .unwrap_or(0);
                self.press(Button::Range(Range::ALL[i.saturating_sub(1)]))
            }
            KeyCode::Char(']') => {
                let i = Range::ALL
                    .iter()
                    .position(|r| *r == self.range)
                    .unwrap_or(0);
                self.press(Button::Range(Range::ALL[(i + 1).min(Range::ALL.len() - 1)]))
            }
            KeyCode::Char('a') => self.answer_key(Answer::Allow, calm),
            KeyCode::Char('d') => self.answer_key(Answer::Deny, calm),
            KeyCode::Char('w') if is_about_an_address(&self.buttons) => {
                self.answer_key(Answer::Always, calm)
            }
            KeyCode::Char('e') if !calm && self.tab == Tab::System => self.too_soon(),
            KeyCode::Char('s') if in_list => self.agent_key(|b| matches!(b, Button::Stop(_)), calm),
            KeyCode::Char(c @ ('g' | 'n')) if in_list && self.agents.rows().is_empty() => {
                let command = if c == 'g' { "start.open" } else { "agent.open" };
                AppEffect::Command(command.into())
            }
            KeyCode::Char('g') | KeyCode::Enter if in_list => {
                let goes = |b: &Button| match b {
                    Button::Go(_) | Button::Attach(_) => true,
                    Button::Command(c) => c.starts_with("plans.show "),
                    _ => false,
                };
                self.agent_key(goes, calm)
            }
            KeyCode::Char('v') if in_list => {
                let is_it =
                    |b: &Button| matches!(b, Button::Command(c) if c.starts_with("review.open "));
                self.agent_key(is_it, calm)
            }
            KeyCode::Char('o' | ' ') if in_list => {
                self.agent_key(|b| matches!(b, Button::Show(..)), true)
            }
            KeyCode::Up if in_list => self.go(-1),
            KeyCode::Down if in_list => self.go(1),
            KeyCode::PageUp if in_list => self.go(-PAGE),
            KeyCode::PageDown if in_list => self.go(PAGE),
            KeyCode::Home if in_list => self.go(isize::MIN),
            KeyCode::End if in_list => self.go(isize::MAX),
            KeyCode::Up if self.tab == Tab::System => {
                self.process = self.process.saturating_sub(1);
                AppEffect::Redraw
            }
            KeyCode::Down if self.tab == Tab::System => {
                if self.process + 1 < self.processes().len() {
                    self.process += 1;
                }
                AppEffect::Redraw
            }
            KeyCode::Char('e') if self.tab == Tab::System => self.press(Button::End),
            _ => AppEffect::None,
        }
    }

    fn handle_mouse(&mut self, event: MouseEvent) -> AppEffect {
        match event.kind {
            MouseKind::Down(MouseButton::Left) => {
                let hit = self
                    .buttons
                    .iter()
                    .rev()
                    .find(|(r, _)| {
                        event.x >= r.x
                            && event.x < r.right()
                            && event.y >= r.y
                            && event.y < r.bottom()
                    })
                    .map(|(r, b)| (*r, b.clone()));
                match hit {
                    // Another question, or this window, may have come under
                    // the pointer just now.
                    Some(spot @ (_, Button::Answer(..) | Button::Stop(_) | Button::Attach(_)))
                        if !self.is_steady(&spot) =>
                    {
                        self.too_soon()
                    }
                    Some((_, b)) => {
                        self.message = None;
                        self.press(b)
                    }
                    None => AppEffect::None,
                }
            }
            MouseKind::ScrollDown if self.tab == Tab::Ai => self.go(1),
            MouseKind::ScrollUp if self.tab == Tab::Ai => self.go(-1),
            MouseKind::ScrollDown if self.tab == Tab::System => {
                if self.process + 1 < self.processes().len() {
                    self.process += 1;
                }
                AppEffect::Redraw
            }
            MouseKind::ScrollUp if self.tab == Tab::System => {
                self.process = self.process.saturating_sub(1);
                AppEffect::Redraw
            }
            _ => AppEffect::None,
        }
    }

    fn render(&mut self, area: TuiRect, buf: &mut Buffer, theme: &Theme) {
        self.take_done();
        // Not for a window that came back with its session and is not seen.
        if !std::mem::replace(&mut self.looked, true) {
            self.background.look();
        }
        self.images.clear();
        self.buttons.clear();
        let mut buttons = Vec::new();
        {
            let mut ui = Ui {
                buf,
                theme,
                buttons: &mut buttons,
                area,
            };
            if area.height < 4 || area.width < 20 {
                self.note_spots(Instant::now());
                return;
            }
            self.draw_tabs(&mut ui);
            let body = TuiRect::new(area.x, area.y + 2, area.width, area.height - 3);
            // Not over the last line, which is the footer's.
            ui.area = body;
            match self.tab {
                Tab::Overview => self.draw_overview(&mut ui, body),
                Tab::Ai => self.draw_ai(&mut ui, body),
                Tab::System => self.draw_system(&mut ui, body),
                Tab::History => self.draw_history(&mut ui, body),
            }
            ui.area = area;
            self.draw_footer(&mut ui);
        }
        self.buttons = buttons;
        self.note_spots(Instant::now());
    }

    fn images(&self) -> Vec<AppImage> {
        self.images.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::{AuditInfo, ExternalAgent, ModelsInfo, PaneRow, SessionRow, history};
    use termos_core::agents::{Act, Kind, Note, Question, Seat, Used};
    use termos_core::input::Mods;
    use termos_core::journal::{Event, Record};
    use termos_hw::{CpuSample, DiskSample, MemorySample, NetSample, ProcessSample, Sample};

    const NOW: i64 = 1_793_707_200;

    type Calls = Arc<Mutex<Vec<String>>>;

    struct FixtureGather(Calls);

    fn snapshot(range: Range) -> Snapshot {
        let mut records = Vec::new();
        for i in 0..60 {
            records.push(Record {
                time: NOW - 3_600 + i * 60,
                event: Event::System {
                    cpu: 20.0 + (i % 10) as f32 * 5.0,
                    memory_used: 6 << 30,
                    memory_total: 16 << 30,
                    rx_per_sec: 0,
                    tx_per_sec: 0,
                },
            });
        }
        records.push(Record {
            time: NOW - 1_200,
            event: Event::Usage {
                session: "s1".into(),
                provider: "fixture".into(),
                model: "fixture-coder".into(),
                input: 12_000,
                output: 800,
                cache_read: 0,
                cache_write: 0,
                cost: Some(0.42),
            },
        });
        for d in ["allowed", "approved", "refused"] {
            records.push(Record {
                time: NOW - 1_100,
                event: Event::Tool {
                    session: "s1".into(),
                    tool: "run_command".into(),
                    decision: d.into(),
                },
            });
        }
        records.push(Record {
            time: NOW - 600,
            event: Event::Action {
                what: "ended process 4242 (runaway)".into(),
            },
        });
        let mut s = Snapshot::empty(range);
        s.taken = NOW;
        s.version = "0.0.0".into();
        s.history = history(&records, range, NOW);
        s.sample = Some(Sample {
            cpu: CpuSample {
                total: 37.0,
                ..CpuSample::default()
            },
            memory: MemorySample {
                used: 6 << 30,
                total: 16 << 30,
                ..MemorySample::default()
            },
            net: NetSample {
                rx_per_sec: 2048,
                tx_per_sec: 512,
            },
            disks: vec![DiskSample {
                mount: "/".into(),
                fs: "ext4".into(),
                total: 500 << 30,
                available: 200 << 30,
                removable: false,
            }],
            processes: vec![
                ProcessSample {
                    pid: 4242,
                    name: "runaway".into(),
                    cpu: 97.0,
                    memory: 300 << 20,
                },
                ProcessSample {
                    pid: 777,
                    name: "editor".into(),
                    cpu: 3.0,
                    memory: 80 << 20,
                },
            ],
            ..Sample::default()
        });
        s.sessions = vec![SessionRow {
            name: "main".into(),
            workspaces: 2,
            panes: 2,
            clients: 1,
        }];
        s.panes = vec![
            PaneRow {
                id: 1,
                session: "main".into(),
                name: "bash".into(),
                kind: "term".into(),
                focused: true,
            },
            PaneRow {
                id: 5,
                session: "main".into(),
                name: "claude".into(),
                kind: "term".into(),
                focused: false,
            },
        ];
        s.audit = AuditInfo {
            logs: 3,
            broken: Vec::new(),
        };
        s.models = ModelsInfo {
            router: None,
            installed: vec![("org/fixture-gguf".into(), 4 << 30)],
        };
        s.mcp = vec![("files".into(), "mcp-files".into())];
        s.external = vec![ExternalAgent {
            name: "claude".into(),
            description: "Claude Code".into(),
            running: 1,
        }];
        s.logs = vec![
            "2026-11-03T11:58:01.000Z  INFO termos: session main started".into(),
            "2026-11-03T11:59:30.000Z  WARN termos: a plugin was slow".into(),
        ];
        s
    }

    impl Gather for FixtureGather {
        fn snapshot(&mut self, range: Range, journal: bool) -> Snapshot {
            self.0
                .lock()
                .expect("calls")
                .push(format!("refresh {} {journal}", range.label()));
            snapshot(range)
        }
        fn end_process(&mut self, pid: u32, name: &str) -> Result<String, String> {
            self.0
                .lock()
                .expect("calls")
                .push(format!("end {pid} {name}"));
            Ok(format!("ended process {pid} ({name})"))
        }
        fn close_pane(&mut self, id: u64) -> Result<String, String> {
            self.0.lock().expect("calls").push(format!("close {id}"));
            Err("no pane %9".into())
        }
        fn open_pane(
            &mut self,
            argv: Vec<String>,
            cwd: Option<std::path::PathBuf>,
        ) -> Result<String, String> {
            let call = format!("open {} in {cwd:?}", argv.join(" "));
            self.0.lock().expect("calls").push(call);
            Ok("opened".into())
        }
    }

    fn own(state: State, id: &str) -> Row {
        let mut r = Row::new(Key::fresh(), Kind::Own, "termos", state, Instant::now());
        r.account = Some("default".into());
        r.model = "fixture/fixture-coder".into();
        r.conversation = Some(id.into());
        r.used = Some(Used {
            tokens: 12_800,
            cost: Some(0.42),
        });
        r.can_stop = true;
        r
    }

    fn asking(command: &str) -> Row {
        let mut r = own(State::Asks, "s2");
        let q =
            Question::new(Asks::Permission, command).with("why", "commands ask in this profile");
        r.question = Some(q.answerable(None));
        r
    }

    /// The window over one agent that works and one that asks; what is done
    /// to them goes into the calls.
    fn center() -> (CommandCenter, Calls, Seat) {
        let calls: Calls = Arc::default();
        let c = Arc::clone(&calls);
        let agents = Agents::default();
        let done = Arc::clone(&calls);
        let seat = agents.seat_with(move |act| {
            done.lock().expect("calls").push(match act {
                Act::Answer(_, a) => format!("{a:?}"),
                Act::Stop(_) => "Stop".into(),
            });
            true
        });
        seat.set(vec![own(State::WORKING, "s1"), asking("cargo test")]);
        let app = CommandCenter::open(
            Box::new(move || Box::new(FixtureGather(c)) as Box<dyn Gather>),
            &agents,
        )
        .with_time_zone(jiff::tz::TimeZone::UTC);
        (app, calls, seat)
    }

    /// As if the user had looked at the window for a while.
    fn look(app: &mut CommandCenter) {
        let earlier = Instant::now().checked_sub(Calm::TIME);
        let calm = Calm::starts(earlier.expect("up for a while"));
        app.calm = calm;
        app.spots.iter_mut().for_each(|(_, c)| *c = calm);
    }

    fn answers(calls: &Calls) -> Vec<String> {
        let calls = calls.lock().expect("calls");
        let answered = calls.iter().filter(|c| *c == "Allow" || *c == "Deny");
        answered.cloned().collect()
    }

    /// Lets the window's thread answer.
    fn settle(app: &mut CommandCenter, until: impl Fn(&CommandCenter) -> bool) {
        let start = Instant::now();
        while !until(app) {
            assert!(start.elapsed() < Duration::from_secs(5), "no answer");
            std::thread::sleep(Duration::from_millis(5));
            app.catch_up();
        }
    }

    fn render(app: &mut CommandCenter) -> String {
        render_wide(app, 100)
    }

    fn render_wide(app: &mut CommandCenter, cols: u16) -> String {
        drawn(app, cols, 30, &Theme::default())
    }

    fn drawn(app: &mut CommandCenter, cols: u16, rows: u16, theme: &Theme) -> String {
        let area = TuiRect::new(0, 0, cols, rows);
        let mut buf = Buffer::empty(area);
        app.render(area, &mut buf, theme);
        let mut out = String::new();
        for y in 0..area.height {
            let line: String = (0..area.width)
                .map(|x| buf.cell((x, y)).map_or(" ", |c| c.symbol()))
                .collect();
            out.push_str(line.trim_end());
            out.push('\n');
        }
        out
    }

    fn click(app: &mut CommandCenter, screen: &str, label: &str) -> AppEffect {
        let (x, y) = screen
            .lines()
            .enumerate()
            .find_map(|(y, l)| {
                l.find(label).map(|i| {
                    (
                        u16::try_from(UnicodeWidthStr::width(&l[..i])).expect("narrow"),
                        u16::try_from(y).expect("short"),
                    )
                })
            })
            .unwrap_or_else(|| panic!("{label:?} not on screen:\n{screen}"));
        app.handle_mouse(MouseEvent {
            kind: MouseKind::Down(MouseButton::Left),
            x: x + 1,
            y,
            mods: Mods::empty(),
        })
    }

    fn loaded(app: &mut CommandCenter) {
        app.on_timer(Instant::now());
        settle(app, |a| a.loaded);
    }

    #[test]
    fn series_start_with_data_and_stretch_to_the_width() {
        assert_eq!(
            series(&[None, None, Some(1.0), None, Some(3.0)]),
            [1.0, 0.0, 3.0]
        );
        assert_eq!(stretch(&[1.0, 2.0], 2, 4), [1.0, 1.0, 2.0, 2.0]);
        // The newest half of the range keeps the right half of the width.
        assert_eq!(stretch(&[5.0], 2, 4), [5.0, 5.0]);
        assert!(stretch(&[], 2, 4).is_empty());
    }

    #[test]
    fn every_tab_from_fixtures() {
        let (mut app, calls, _seat) = center();
        assert!(app.busy(), "reading at first");
        loaded(&mut app);
        assert!(!app.busy());
        assert_eq!(calls.lock().expect("calls")[0], "refresh 24 h true");
        for (n, name) in ["1", "2", "3", "4"]
            .iter()
            .zip(["overview", "ai", "system", "history"])
        {
            app.handle_key(KeyEvent::ch(n.chars().next().expect("digit")));
            insta::assert_snapshot!(name, render(&mut app));
        }
        // The CPU history as a picture, over the braille.
        assert!(app.images().iter().all(|i| i.pixels_only));
        assert_eq!(app.images().len(), 1);
    }

    #[test]
    fn agents_are_approved_denied_and_stopped() {
        let (mut app, calls, seat) = center();
        loaded(&mut app);
        let screen = render(&mut app);
        look(&mut app);
        click(&mut app, &screen, "[Allow]");
        assert_eq!(answers(&calls), ["Allow"]);
        // Its answer is on the way: nothing to answer until it asks again.
        let screen = render(&mut app);
        assert!(screen.contains("your yes is sent"), "{screen}");
        assert!(!screen.contains("[Allow]"), "{screen}");
        seat.set(vec![own(State::WORKING, "s1"), asking("cargo build")]);
        app.handle_key(KeyEvent::ch('2'));
        render(&mut app);
        look(&mut app);
        app.handle_key(KeyEvent::ch('d'));
        assert_eq!(answers(&calls), ["Allow", "Deny"]);
        let screen = render(&mut app);
        // Not one that has only just come under the pointer.
        click(&mut app, &screen, "[Stop]");
        assert!(!calls.lock().expect("calls").contains(&"Stop".to_owned()));
        look(&mut app);
        click(&mut app, &screen, "[Stop]");
        assert_eq!(app.handle_key(KeyEvent::ch('q')), AppEffect::Close);
        let calls = calls.lock().expect("calls").clone();
        assert!(calls.contains(&"Stop".to_owned()), "{calls:?}");
        // Opening related windows runs desktop commands.
        let (mut app, _, _seat) = center();
        loaded(&mut app);
        app.handle_key(KeyEvent::ch('2'));
        let screen = render(&mut app);
        assert_eq!(
            click(&mut app, &screen, "[Audit]"),
            AppEffect::Command("audit.open s2".into())
        );
        assert_eq!(
            click(&mut app, &screen, "[claude (1 open)]"),
            AppEffect::Command("agent.external claude".into())
        );
    }

    #[test]
    fn who_has_no_agent_gets_a_way_to_one() {
        let (mut app, _, seat) = center();
        seat.set(Vec::new());
        loaded(&mut app);
        app.handle_key(KeyEvent::ch('2'));
        let screen = render(&mut app);
        let command = |c: &str| AppEffect::Command(c.into());
        assert_eq!(
            click(&mut app, &screen, "[Get started  g]"),
            command("start.open")
        );
        assert_eq!(app.handle_key(KeyEvent::ch('g')), command("start.open"));
        assert_eq!(app.handle_key(KeyEvent::ch('n')), command("agent.open"));
        // With agents, `g` goes to the chosen one.
        seat.set(vec![own(State::WORKING, "s1")]);
        render(&mut app);
        look(&mut app);
        assert_ne!(app.handle_key(KeyEvent::ch('g')), command("start.open"));
        assert_eq!(app.handle_key(KeyEvent::ch('n')), AppEffect::None);
    }

    /// What was on the screen is what is answered, or nothing.
    #[test]
    fn a_question_that_changed_is_not_answered() {
        let (mut app, calls, seat) = center();
        loaded(&mut app);
        seat.set(vec![asking("ls")]);
        let screen = render(&mut app);
        look(&mut app);
        // It changes between the draw and the key, or the click.
        seat.set(vec![asking("rm -rf build")]);
        app.handle_key(KeyEvent::ch('a'));
        assert!(answers(&calls).is_empty());
        assert!(
            app.message
                .as_ref()
                .is_some_and(|m| m.0.contains("nothing was answered")),
            "{:?}",
            app.message
        );
        click(&mut app, &screen, "[Allow]");
        assert!(answers(&calls).is_empty());
        // The new one is on the screen now, but only just.
        let screen = render(&mut app);
        assert!(screen.contains("rm -rf build"), "{screen}");
        app.handle_key(KeyEvent::ch('a'));
        click(&mut app, &screen, "[Allow]");
        assert!(answers(&calls).is_empty());
        assert!(
            app.message
                .as_ref()
                .is_some_and(|m| m.0.contains("just come up")),
            "{:?}",
            app.message
        );
        // The window comes forward while the user types, or under the pointer:
        // that was meant for another one.
        look(&mut app);
        app.focused();
        app.handle_key(KeyEvent::ch('a'));
        app.handle_key(KeyEvent::ch('s'));
        click(&mut app, &screen, "[Allow]");
        assert!(answers(&calls).is_empty());
        assert!(!calls.lock().expect("calls").contains(&"Stop".to_owned()));
        // Drawn again, the same question keeps its time.
        look(&mut app);
        render(&mut app);
        app.handle_key(KeyEvent::ch('a'));
        assert_eq!(answers(&calls), ["Allow"]);
    }

    /// Who types a sentence goes on when this window comes forward, for longer
    /// than the moment it takes to read a question.
    #[test]
    fn a_sentence_answers_nothing() {
        let (mut app, calls, seat) = center();
        loaded(&mut app);
        let mut row = asking("rm -rf build");
        row.place = Some(Place {
            session: "main".into(),
            pane: PaneId(5),
        });
        row.folder = Some("/w/app".into());
        seat.set(vec![row]);
        app.handle_key(KeyEvent::ch('2'));
        render(&mut app);
        look(&mut app);
        app.focused();
        let start = Instant::now();
        let keys = "and avoid a gap, said dad,\nas 2 keys do\nin 3 ways".chars();
        for c in keys {
            let effect = app.handle_key(match c {
                '\n' => KeyEvent::plain(KeyCode::Enter),
                c => KeyEvent::ch(c),
            });
            // Going to the agent would bring the next key into its question.
            let stays = matches!(effect, AppEffect::None | AppEffect::Redraw);
            assert!(stays, "{c:?}: {effect:?}");
            render(&mut app);
            std::thread::sleep(Duration::from_millis(40));
        }
        assert!(start.elapsed() > Calm::TIME);
        let did = calls.lock().expect("calls").clone();
        assert!(did.iter().all(|c| c.starts_with("refresh")), "{did:?}");
        assert_eq!(app.confirm, None);
        app.handle_key(KeyEvent::ch('1'));
        render(&mut app);
        std::thread::sleep(Calm::TIME);
        app.handle_key(KeyEvent::ch('a'));
        assert_eq!(answers(&calls), ["Allow"]);
    }

    /// Longer ago than any of [`many`] began.
    const HOURS: Duration = Duration::from_secs(4 * 60 * 60);

    /// `n` agents of every kind, in every state, for a list whose clock is
    /// [`HOURS`] ahead.
    fn many(n: usize) -> Vec<Row> {
        let plan = Key::fresh();
        let now = Instant::now() + HOURS;
        (0..n)
            .map(|i| {
                let minutes = u64::try_from(i * 7 % 200).expect("small");
                let since = now - Duration::from_secs(minutes * 60 + 30);
                let (kind, who, key) = match i % 10 {
                    7 => (
                        Kind::Plan,
                        "harness",
                        if i == 7 { plan } else { Key::fresh() },
                    ),
                    8 | 9 => (Kind::Task { plan }, "codex", Key::fresh()),
                    5 => (Kind::Background, "claude", Key::fresh()),
                    2 | 4 => (Kind::Cli, "codex", Key::fresh()),
                    _ => (Kind::Cli, "claude", Key::fresh()),
                };
                let state = match i {
                    0 | 3 => State::Asks,
                    4 => State::Failed,
                    6 => State::Finished { seen: false },
                    _ if i % 10 == 1 => State::Idle,
                    _ if i % 10 == 2 => State::Working { progress: Some(42) },
                    _ => State::WORKING,
                };
                let mut r = Row::new(key, kind, who, state, since);
                r.account = Some(if i % 3 == 0 { "work" } else { "default" }.into());
                r.folder = Some(format!("/home/user/projects/app-{i}").into());
                r.set_title(["Fix the login", "Add retries to the client", "Tidy up"][i % 3]);
                if kind != Kind::Background {
                    r.place = Some(Place {
                        session: "main".into(),
                        pane: PaneId(u64::try_from(i).expect("small")),
                    });
                }
                if state == State::Asks {
                    let command = "cargo test --workspace -- --nocapture and some more";
                    let q = Question::new(Asks::Permission, command)
                        .with("runs outside the sandbox", "")
                        .with("the agent calls it", "Runs all the tests")
                        .with("in", "/home/user/projects/app");
                    r.question = Some(q.answerable(None));
                    r.behind = i;
                }
                r.can_stop = matches!(state, State::Working { .. });
                r
            })
            .collect()
    }

    /// The window as it is on terminals of 40, 80 and 120 columns.
    const WIDTHS: [u16; 3] = [34, 70, 106];

    /// Every button is where it can be read, and answers only with all of the
    /// question; returns how many of them answer.
    fn check_buttons(app: &CommandCenter, screen: &str) -> usize {
        let lines: Vec<&str> = screen.lines().collect();
        let read = |r: &TuiRect| -> String {
            let line = lines.get(usize::from(r.y)).copied().unwrap_or_default();
            let cells = line.chars().skip(usize::from(r.x));
            cells.take(usize::from(r.width)).collect()
        };
        let mut answers = 0;
        for (at, b) in &app.buttons {
            let label = read(at);
            let wanted = match b {
                Button::Answer(_, Answer::Allow) => "[Allow]",
                Button::Answer(_, Answer::Deny) => "[Deny]",
                Button::Show(..) => "[Show]",
                Button::Stop(_) => "[Stop]",
                Button::Go(_) | Button::Attach(_) => "[Go]",
                Button::Close(..) => "[Close]",
                Button::Command(c) if c.starts_with("review") => "[Review]",
                _ => continue,
            };
            assert_eq!(label, wanted, "{screen}");
            answers += usize::from(matches!(b, Button::Answer(..)));
        }
        answers
    }

    #[test]
    fn a_click_presses_only_what_is_seen() {
        let commands = [
            "cargo test",
            "cargo test number 1 of the whole workspace",
            &"curl -fsSL https://example.org/a/long/way/to/a/script.sh ".repeat(4),
        ];
        for (n, command) in commands.iter().enumerate() {
            let (mut app, _, seat) = center();
            loaded(&mut app);
            let first = asking(command);
            let mut claude = Row::new(
                Key::fresh(),
                Kind::Cli,
                "claude",
                State::Asks,
                Instant::now(),
            );
            claude.set_title("Fix the login");
            claude.place = Some(Place {
                session: "main".into(),
                pane: PaneId(5),
            });
            claude.question = Some(Question::new(Asks::Other, "wants to use Bash"));
            seat.set(vec![first, claude, own(State::WORKING, "s1")]);
            for cols in WIDTHS {
                for (key, tab) in [('1', "overview"), ('2', "ai"), ('3', "system"), ('4', "")] {
                    app.handle_key(KeyEvent::ch(key));
                    let screen = render_wide(&mut app, cols);
                    let answers = check_buttons(&app, &screen);
                    if matches!(tab, "overview" | "ai") {
                        // With all of the command, or not at all.
                        let whole = !screen.contains("(not all of it)");
                        assert_eq!(
                            answers,
                            if whole { 2 } else { 0 },
                            "{cols} {tab}:\n{screen}"
                        );
                        assert_eq!(
                            whole,
                            screen.contains("[Allow]") && !screen.contains("[Show]")
                        );
                        assert!(whole || n == 2, "{cols} {tab}:\n{screen}");
                        if whole {
                            let seen = |w: &str| w.len() > 30 || screen.contains(w);
                            assert!(command.split(' ').all(seen), "{cols} {tab}:\n{screen}");
                        }
                        if n == 1 && cols < 100 {
                            insta::assert_snapshot!(format!("{tab}-{cols}"), screen);
                        }
                    }
                }
            }
        }
    }

    /// A CLI that wants to reach an address, as the desktop asks for it.
    fn wants(host: &str) -> Row {
        let mut r = Row::new(
            Key::fresh(),
            Kind::Cli,
            "claude",
            State::Asks,
            Instant::now(),
        );
        r.set_title("Fix the login");
        r.folder = Some("/home/you/app".into());
        r.place = Some(Place {
            session: "main".into(),
            pane: PaneId(5),
        });
        let q = Question::new(Asks::Address, &format!("Claude Code wants to reach {host}"))
            .with("What it reads, it can send there: your files, too.", "")
            .with(
                "Not sure? Say No: the rest goes on, and a new window asks again.",
                "",
            );
        r.question = Some(q.answerable(None));
        r
    }

    /// Three answers, and all that helps to choose one is on the screen of 80
    /// columns, in the first tab too.
    #[test]
    fn an_address_has_three_answers() {
        let (mut app, calls, seat) = center();
        loaded(&mut app);
        for (key, tab) in [('1', "overview"), ('2', "ai")] {
            seat.set(vec![wants("crates.io"), own(State::WORKING, "s1")]);
            app.handle_key(KeyEvent::ch(key));
            let screen = drawn(&mut app, 76, 20, &Theme::default());
            insta::assert_snapshot!(format!("address-{tab}"), screen);
        }
        // A name can be long, and others wait behind it.
        let long = "github.com.a-very-long-name-that-goes-on.for-more-than-a-line.evil.example";
        let mut row = wants(long);
        row.behind = 2;
        seat.set(vec![row]);
        for key in ['1', '2'] {
            app.handle_key(KeyEvent::ch(key));
            let screen = drawn(&mut app, 70, 20, &Theme::default());
            assert!(screen.contains("[This window] [Always here]"), "{screen}");
            assert!(screen.contains("evil.example"), "{screen}");
        }
        for (key, answer) in [('a', "Allow"), ('w', "Always"), ('d', "Deny")] {
            seat.set(vec![wants("crates.io")]);
            render(&mut app);
            look(&mut app);
            app.handle_key(KeyEvent::ch(key));
            assert_eq!(calls.lock().expect("calls").last().expect("one"), answer);
        }
        // Not for a command.
        seat.set(vec![asking("cargo test")]);
        render(&mut app);
        look(&mut app);
        let before = calls.lock().expect("calls").len();
        app.handle_key(KeyEvent::ch('w'));
        assert_eq!(calls.lock().expect("calls").len(), before);
    }

    /// How far a program is, and what it says it does, in every width.
    #[test]
    fn a_programs_own_words_are_in_the_list() {
        let (mut app, _, seat) = center();
        loaded(&mut app);
        let mut r = Row::new(
            Key::fresh(),
            Kind::Cli,
            "claude-code",
            State::Working { progress: Some(42) },
            Instant::now(),
        );
        r.place = Some(Place {
            session: "main".into(),
            pane: PaneId(5),
        });
        r.note = Note::new("Reading the tests of the crate that has the parser in it");
        seat.set(vec![r]);
        app.handle_key(KeyEvent::ch('2'));
        for cols in [34, 70, 106] {
            let screen = render_wide(&mut app, cols);
            assert!(screen.contains("says: Reading the tests"), "{screen}");
            assert!(screen.contains("work 42%"), "{screen}");
            assert!(screen.contains("[Go]"), "{screen}");
        }
    }

    /// No agent, one, ten and sixty, in every width.
    #[test]
    fn the_list_in_every_size() {
        for n in [0, 1, 10, 60] {
            let (mut app, _, seat) = center();
            loaded(&mut app);
            seat.set(many(n));
            app.list.ahead = HOURS;
            app.handle_key(KeyEvent::ch('2'));
            for cols in WIDTHS {
                let screen = render_wide(&mut app, cols);
                let answers = check_buttons(&app, &screen);
                // The first one asks, and can be answered in every size.
                assert_eq!(answers, if n == 0 { 0 } else { 2 }, "{n} {cols}:\n{screen}");
                insta::assert_snapshot!(format!("agents-{n}-{cols}"), screen);
            }
        }
    }

    /// Whatever is chosen, in a low window too: a question is there with its
    /// answers, or can be opened, and there is a way to the agent.
    #[test]
    fn nothing_that_matters_is_cut_in_any_size() {
        use termos_render::icons::{IconSet, Mark};
        let mut rows = many(10);
        rows[2].note = Note::new("Reading the tests of the crate that has the parser in it");
        rows[7].state = State::Working {
            progress: Some(100),
        };
        rows[8].state = State::Asks;
        rows[8].question = Some(Question::new(Asks::Permission, "make install").answerable(None));
        // It says that it waits, and no more.
        rows[3].question = Some(Question::new(Asks::Other, ""));
        for set in IconSet::ALL {
            let (mut app, _, seat) = center();
            loaded(&mut app);
            seat.set(rows.clone());
            let theme = Theme {
                icons: set,
                ..Theme::default()
            };
            for (cols, high) in WIDTHS
                .into_iter()
                .flat_map(|w| (10..=40).map(move |h| (w, h)))
            {
                for row in &rows {
                    app.handle_key(KeyEvent::ch('2'));
                    app.list.pick(row.key);
                    let screen = drawn(&mut app, cols, high, &theme);
                    let what = format!("{set} {cols}x{high} {row:?}:\n{screen}");
                    let answers = check_buttons(&app, &screen);
                    let can = row.question.as_ref().is_some_and(Question::can_answer);
                    assert!(!can || answers == 2 || screen.contains("[Show]"), "{what}");
                    assert!(screen.contains("[Go]"), "{what}");
                    if row.question.as_ref().is_some_and(|q| q.text().is_empty()) {
                        assert!(screen.contains("it does not say what"), "{what}");
                    }
                }
                app.handle_key(KeyEvent::ch('1'));
                let screen = drawn(&mut app, cols, high, &theme);
                check_buttons(&app, &screen);
                let sign = Mark::NeedsYou.glyph(set);
                assert!(screen.contains(&format!("{sign} claude@work")), "{screen}");
                assert!(screen.contains("[Allow]") || screen.contains("[Show]"));
            }
        }
    }

    /// The choice goes with the agent, wherever the list puts it; and what a
    /// key does is for the one that was drawn.
    #[test]
    fn the_choice_follows_the_agent() {
        let (mut app, calls, seat) = center();
        loaded(&mut app);
        let mut rows = many(30);
        seat.set(rows.clone());
        app.handle_key(KeyEvent::ch('2'));
        let drawn = |app: &mut CommandCenter| {
            let screen = render(app);
            check_buttons(app, &screen);
            let chosen = app.list.chosen().expect("one").clone();
            assert!(screen.contains('\u{203a}'), "{screen}");
            (chosen, screen)
        };
        let first = drawn(&mut app).0;
        assert_eq!(first.key, app.agents.rows()[0].key, "where prefix j goes");
        // Down to every one of them, and it is always on the screen.
        let mut seen = vec![first.key];
        for _ in 0..40 {
            app.handle_key(KeyEvent::plain(KeyCode::Down));
            let (chosen, screen) = drawn(&mut app);
            // What stands below it is there as well.
            let folder = chosen.folder.expect("one").display().to_string();
            let asks = chosen.state == State::Asks;
            assert!(screen.contains(&folder) || asks, "{screen}");
            if seen.last() != Some(&chosen.key) {
                seen.push(chosen.key);
            }
        }
        assert_eq!(seen.len(), 30, "the plan's tasks too, when it is chosen");
        app.handle_key(KeyEvent::plain(KeyCode::Home));
        for _ in 0..5 {
            app.handle_key(KeyEvent::plain(KeyCode::Down));
        }
        let fifth = drawn(&mut app).0;
        // It fails now, and goes up in the list.
        let at = rows.iter().position(|r| r.key == fifth.key).expect("it");
        rows[at].state = State::Failed;
        rows[at].can_stop = true;
        seat.set(rows.clone());
        assert_eq!(drawn(&mut app).0.key, fifth.key);
        // A key after it has changed places again is still for that one.
        look(&mut app);
        rows[at].state = State::Idle;
        seat.set(rows.clone());
        let place = fifth.place.expect("a place");
        let go = app.handle_key(KeyEvent::plain(KeyCode::Enter));
        assert_eq!(go, AppEffect::GoTo(place));
        // It ends: back to the first.
        rows.remove(at);
        seat.set(rows);
        assert_eq!(drawn(&mut app).0.key, first.key);
        // Another agent is chosen now, and a key at once is not for it.
        app.handle_key(KeyEvent::ch('d'));
        assert!(answers(&calls).is_empty());
        look(&mut app);
        app.handle_key(KeyEvent::ch('d'));
        assert_eq!(answers(&calls), ["Deny"]);

        // The one that worked ends, and another comes in its place: `s` was
        // not for that one.
        let (mut first, second) = (own(State::WORKING, "s1"), own(State::WORKING, "s2"));
        first.since -= Duration::from_secs(60);
        seat.set(vec![first.clone(), second.clone()]);
        app.list.unpick();
        assert_eq!(drawn(&mut app).0.key, first.key);
        look(&mut app);
        seat.set(vec![second.clone()]);
        assert_eq!(drawn(&mut app).0.key, second.key);
        app.handle_key(KeyEvent::ch('s'));
        assert!(!calls.lock().expect("calls").contains(&"Stop".to_owned()));
        look(&mut app);
        app.handle_key(KeyEvent::ch('s'));
        assert!(calls.lock().expect("calls").contains(&"Stop".to_owned()));
    }

    /// A question that does not fit is opened, and can be allowed once every
    /// line of it has been on the screen, one after the other.
    #[test]
    fn a_long_question_is_read_before_it_is_allowed() {
        let (mut app, calls, seat) = center();
        loaded(&mut app);
        let lines: Vec<String> = (1..=70).map(|i| format!("echo step {i}")).collect();
        seat.set(vec![own(State::WORKING, "s1"), asking(&lines.join("\n"))]);
        app.handle_key(KeyEvent::ch('2'));
        let screen = render(&mut app);
        assert!(screen.contains("[Show]") && !screen.contains("[Allow]"));
        look(&mut app);
        app.handle_key(KeyEvent::ch('a'));
        click(&mut app, &screen, "[Show]");
        let has = |app: &mut CommandCenter, label: &str| {
            let screen = render(app);
            check_buttons(app, &screen);
            look(app);
            screen.contains(label)
        };
        assert!(has(&mut app, "step 1") && has(&mut app, "[Deny]"));
        assert!(!has(&mut app, "[Allow]"));
        app.handle_key(KeyEvent::ch('a'));
        assert!(answers(&calls).is_empty(), "though it may be denied");
        // To the end without what lies between.
        app.handle_key(KeyEvent::plain(KeyCode::End));
        assert!(has(&mut app, "step 70") && !has(&mut app, "[Allow]"));
        app.handle_key(KeyEvent::plain(KeyCode::Home));
        render(&mut app);
        for _ in 0..10 {
            app.handle_key(KeyEvent::plain(KeyCode::PageDown));
            render(&mut app);
        }
        assert!(has(&mut app, "step 70") && has(&mut app, "[Allow]"));
        // In another width it is broken anew.
        render_wide(&mut app, 70);
        assert!(!has(&mut app, "[Allow]"));
        app.handle_key(KeyEvent::ch('q'));
        assert!(has(&mut app, "[Show]"), "back in the list");
        app.handle_key(KeyEvent::ch('o'));
        for _ in 0..10 {
            render(&mut app);
            app.handle_key(KeyEvent::plain(KeyCode::PageDown));
        }
        assert!(has(&mut app, "[Allow]"));
        // It changes: back to the list, nothing answered.
        seat.set(vec![asking("rm -rf build")]);
        app.handle_key(KeyEvent::ch('a'));
        assert!(answers(&calls).is_empty());
        assert!(has(&mut app, "\u{2502} rm -rf build"));
        app.handle_key(KeyEvent::ch('a'));
        assert_eq!(answers(&calls), ["Allow"]);
    }

    /// Ctrl-A is no `a`: who has it in their fingers from elsewhere allows
    /// nothing with it, and ends nothing.
    #[test]
    fn a_key_with_ctrl_or_alt_is_another_key() {
        let (mut app, calls, _seat) = center();
        loaded(&mut app);
        app.handle_key(KeyEvent::ch('2'));
        for c in ['a', 'd', 's', 'q', 'e'] {
            for mods in [Mods::CTRL, Mods::ALT, Mods::SUPER] {
                render(&mut app);
                look(&mut app);
                let done = app.handle_key(KeyEvent::new(KeyCode::Char(c), mods));
                assert_eq!(done, AppEffect::None, "{mods:?} {c}");
            }
        }
        assert_eq!(calls.lock().expect("calls").len(), 1, "it was read once");
        look(&mut app);
        app.handle_key(KeyEvent::ch('a'));
        assert_eq!(answers(&calls), ["Allow"]);
    }

    /// What another window hides is not answered.
    #[test]
    fn nothing_is_answered_under_another_window() {
        let (mut app, calls, _seat) = center();
        loaded(&mut app);
        for tab in ['1', '2'] {
            app.handle_key(KeyEvent::ch(tab));
            let screen = render(&mut app);
            app.covered(true);
            let hidden = render(&mut app);
            assert!(screen.contains("[Allow]") && !hidden.contains("[Allow]"));
            assert!(!hidden.contains("[Deny]"), "{hidden}");
            look(&mut app);
            app.handle_key(KeyEvent::ch('a'));
            click(&mut app, &screen, "[Allow]");
            assert!(answers(&calls).is_empty());
            app.covered(false);
        }
        // Free again, it counts from now.
        render(&mut app);
        app.handle_key(KeyEvent::ch('a'));
        assert!(answers(&calls).is_empty());
        look(&mut app);
        app.handle_key(KeyEvent::ch('a'));
        assert_eq!(answers(&calls), ["Allow"]);
    }

    /// Everything the list says can be read in high contrast (7:1), the chosen
    /// line and the signs too.
    #[test]
    fn the_list_in_high_contrast() {
        use ratatui_core::style::Color as Tui;
        use termos_render::color::Rgb;
        let (mut app, _, seat) = center();
        loaded(&mut app);
        seat.set(many(10));
        app.handle_key(KeyEvent::ch('2'));
        let theme = Theme::from_colors(termos_render::theme::ThemeColors::high_contrast());
        let area = TuiRect::new(0, 0, 106, 22);
        let mut buf = Buffer::empty(area);
        app.render(area, &mut buf, &theme);
        let rgb = |c: Tui, without: Color| match c {
            Tui::Rgb(r, g, b) => Rgb::new(r, g, b),
            Tui::Indexed(i) => theme.rgb(Color::Indexed(i)),
            _ => theme.rgb(without),
        };
        let mut read = 0;
        for (y, x) in (2..area.height - 1).flat_map(|y| (0..area.width).map(move |x| (y, x))) {
            let cell = buf.cell((x, y)).expect("in the area");
            if cell.symbol().trim().is_empty() {
                continue;
            }
            let (fg, bg) = (
                rgb(cell.fg, theme.colors.fg),
                rgb(cell.bg, theme.colors.overlay_bg),
            );
            let ratio = fg.contrast(bg);
            assert!(ratio >= 7.0, "{ratio} at {x},{y}: {cell:?}");
            read += 1;
        }
        assert!(read > 500, "{read}");
    }

    #[test]
    fn sessions_in_the_background_can_be_shown() {
        struct Far;
        impl Sessions for Far {
            fn accounts(&self) -> Vec<(String, std::process::Command)> {
                let list = r#"[{"kind":"background","id":"ab12","sessionId":"b1","state":"working","cwd":"/w/app"}]"#;
                let mut c = if cfg!(windows) {
                    let mut c = std::process::Command::new("cmd");
                    c.args(["/c", "type list.json & rem"]);
                    c
                } else {
                    let mut c = std::process::Command::new("sh");
                    c.args(["-c", "cat list.json"]);
                    c
                };
                let dir = std::env::temp_dir().join(format!("termos-list-{}", std::process::id()));
                std::fs::create_dir_all(&dir).expect("mkdir");
                std::fs::write(dir.join("list.json"), list).expect("write");
                c.current_dir(&dir);
                vec![("work".into(), c)]
            }
            fn attach(&self, account: &str, id: &str) -> Vec<String> {
                vec!["show".into(), account.into(), id.into()]
            }
        }
        let (app, calls, seat) = center();
        let mut app = app.with_sessions(Arc::new(Far));
        loaded(&mut app);
        seat.set(Vec::new());
        assert!(app.agents.rows().is_empty(), "not before it is seen");
        app.handle_key(KeyEvent::ch('2'));
        render(&mut app);
        settle(&mut app, |a| {
            !a.agents.rows().is_empty() && a.background.last() != Look::Running
        });
        let screen = render(&mut app);
        assert!(
            screen.contains("claude@work") && screen.contains("In the background: as of"),
            "{screen}"
        );
        look(&mut app);
        click(&mut app, &screen, "[Go]");
        settle(&mut app, |a| {
            a.message.as_ref().is_some_and(|m| m.0 == "opened")
        });
        let calls = calls.lock().expect("calls").clone();
        assert!(
            calls.contains(&"open show work ab12 in Some(\"/w/app\")".to_owned()),
            "{calls:?}"
        );
        let _ = std::fs::remove_dir_all(
            std::env::temp_dir().join(format!("termos-list-{}", std::process::id())),
        );
    }

    /// Wherever one that asks is shown, there is a way to it, also to a session
    /// in the background.
    #[test]
    fn there_is_a_way_to_whoever_asks() {
        let (mut app, _, seat) = center();
        loaded(&mut app);
        let mut row = Row::new(
            Key::fresh(),
            Kind::Background,
            "claude",
            State::Asks,
            Instant::now(),
        );
        for (text, tabs) in [
            ("waits for: an answer".to_owned(), "12"),
            ("make this\n".repeat(50), "2o"),
        ] {
            row.question = Some(Question::new(Asks::Question, &text));
            seat.set(vec![row.clone()]);
            for key in tabs.chars() {
                app.handle_key(KeyEvent::ch(key));
                let screen = render(&mut app);
                assert!(screen.contains("[Go]"), "{key}:\n{screen}");
                check_buttons(&app, &screen);
            }
            assert_eq!(app.list.is_opened(), tabs == "2o");
        }
        // One that called in a way that has no question.
        row.question = None;
        row.note = Note::new("it asks for a password");
        seat.set(vec![row]);
        for key in ['1', '2'] {
            app.handle_key(KeyEvent::ch(key));
            let screen = render(&mut app);
            assert!(screen.contains("it asks for a password"), "{screen}");
            assert!(screen.contains("[Go]"), "{screen}");
        }
    }

    #[test]
    fn what_is_drawn_over_a_button_takes_its_click_away() {
        let area = TuiRect::new(0, 0, 30, 2);
        let (mut buf, theme) = (Buffer::empty(area), Theme::default());
        let mut buttons = Vec::new();
        let mut ui = Ui {
            buf: &mut buf,
            theme: &theme,
            buttons: &mut buttons,
            area,
        };
        let x = ui.button(4, 0, "Allow", 1);
        ui.button(x, 0, "Deny", 2);
        ui.text(0, 0, "hides", Style::new());
        ui.text(0, 1, "does not", Style::new());
        assert_eq!(buttons, [(TuiRect::new(12, 0, 6, 1), 2)]);
    }

    #[test]
    fn go_shows_the_agents_pane_and_a_change_wakes_the_window() {
        let (mut app, _, seat) = center();
        loaded(&mut app);
        let woken = Arc::new(Mutex::new(0));
        let w = Arc::clone(&woken);
        app.set_waker(AppWaker::new(move || *w.lock().expect("lock") += 1));
        let mut r = own(State::WORKING, "s1");
        r.place = Some(Place {
            session: "other".into(),
            pane: PaneId(9),
        });
        let place = r.place.clone().expect("a place");
        seat.set(vec![r.clone()]);
        r.state = State::Idle;
        seat.set(vec![r]);
        assert_eq!(*woken.lock().expect("lock"), 1, "once, until it draws");
        app.handle_key(KeyEvent::ch('2'));
        let screen = render(&mut app);
        assert_eq!(click(&mut app, &screen, "[Go]"), AppEffect::GoTo(place));
    }

    #[test]
    fn processes_end_and_panes_close_after_asking() {
        let (mut app, calls, _seat) = center();
        loaded(&mut app);
        app.handle_key(KeyEvent::ch('3'));
        let screen = render(&mut app);
        look(&mut app);
        // Select the second process, then End: it asks first.
        click(&mut app, &screen, "editor");
        app.handle_key(KeyEvent::plain(KeyCode::Up));
        app.handle_key(KeyEvent::ch('e'));
        let asking = render(&mut app);
        assert!(asking.contains("End process 4242 (runaway)?"), "{asking}");
        app.handle_key(KeyEvent::ch('y'));
        settle(&mut app, |a| a.message.is_some());
        let done = render(&mut app);
        assert!(done.contains("ended process 4242 (runaway)"), "{done}");
        // Close asks too, and a failure says so.
        click(&mut app, &done, "[Close]");
        let asking = render(&mut app);
        assert!(asking.contains("Close pane %1 (bash)?"), "{asking}");
        click(&mut app, &asking, "[Yes  y]");
        settle(&mut app, |a| a.message.as_ref().is_some_and(|m| m.1));
        // No, then nothing happens.
        let screen = render(&mut app);
        click(&mut app, &screen, "[Close]");
        app.handle_key(KeyEvent::ch('n'));
        let screen = render(&mut app);
        let first = Place {
            session: "main".into(),
            pane: PaneId(1),
        };
        assert_eq!(click(&mut app, &screen, "[Go]"), AppEffect::GoTo(first));
        let calls = calls.lock().expect("calls").clone();
        let actions: Vec<&String> = calls.iter().filter(|c| !c.starts_with("refresh")).collect();
        assert_eq!(actions, ["end 4242 runaway", "close 1"]);
    }

    #[test]
    fn the_range_reads_the_history_again() {
        let (mut app, calls, _seat) = center();
        loaded(&mut app);
        app.handle_key(KeyEvent::ch('4'));
        let screen = render(&mut app);
        click(&mut app, &screen, "[7 days]");
        settle(&mut app, |a| a.snap.history.range == Range::Week);
        app.handle_key(KeyEvent::ch('['));
        settle(&mut app, |a| a.snap.history.range == Range::Day);
        assert!(
            calls
                .lock()
                .expect("calls")
                .contains(&"refresh 7 days true".to_owned())
        );
        // The timer refreshes without reading the history again.
        app.on_timer(Instant::now());
        let start = Instant::now();
        while !calls
            .lock()
            .expect("calls")
            .contains(&"refresh 24 h false".to_owned())
        {
            assert!(start.elapsed() < Duration::from_secs(5), "no refresh");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(app.deadline().is_some_and(|d| d > Instant::now()));
    }
}
