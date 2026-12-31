// SPDX-License-Identifier: GPL-3.0-or-later
//! The harness window (`harness.open`, D-099, D-100).
//!
//! The goal line at the top; below, the plan's tasks on the left (state,
//! kind, title, who does or did it, time) and the selected task on the
//! right (where it goes and why, its prompt, what it did, its answer).
//! A plan waits for **Run**; until then its tasks can be edited, given
//! another kind or backend, moved or dropped. While it runs, a task or the
//! whole run can be stopped.

use std::time::{Duration, Instant};

use ratatui_core::buffer::Buffer;
use ratatui_core::layout::Rect as TuiRect;
use termos_core::agents::{Calm, Place};
use termos_core::app::{App, AppAttention, AppEffect, AppWaker, tui_style};
use termos_core::config::harness::TaskKind;
use termos_core::input::{KeyCode, KeyEvent, Mods, MouseButton, MouseEvent, MouseKind};
use termos_render::cell::{Attrs, Style};
use termos_render::icons::Icon;
use termos_render::theme::Theme;
use unicode_width::{UnicodeWidthChar as _, UnicodeWidthStr as _};

use crate::runner::{Answer, CheckResult, Checked, Harness, Phase, RunView, TaskState, TaskView};

/// A one-line text field.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Field {
    pub text: String,
    /// The cursor, in characters.
    pub cursor: usize,
}

impl Field {
    fn with(text: &str) -> Self {
        Self {
            text: text.to_owned(),
            cursor: text.chars().count(),
        }
    }

    fn byte(&self, at: usize) -> usize {
        self.text
            .char_indices()
            .nth(at)
            .map_or(self.text.len(), |(i, _)| i)
    }

    fn insert(&mut self, s: &str) {
        let at = self.byte(self.cursor);
        self.text.insert_str(at, s);
        self.cursor += s.chars().count();
    }

    /// A key for the field; `false` when it is not a field key.
    fn key(&mut self, k: KeyEvent) -> bool {
        let len = self.text.chars().count();
        match (k.code, k.mods) {
            (KeyCode::Char('u'), Mods::CTRL) => {
                let at = self.byte(self.cursor);
                self.text.replace_range(..at, "");
                self.cursor = 0;
            }
            (KeyCode::Char('a'), Mods::CTRL) | (KeyCode::Home, _) => self.cursor = 0,
            (KeyCode::Char('e'), Mods::CTRL) | (KeyCode::End, _) => self.cursor = len,
            (KeyCode::Char(c), m) if !m.intersects(Mods::CTRL | Mods::ALT | Mods::SUPER) => {
                self.insert(c.encode_utf8(&mut [0; 4]));
            }
            (KeyCode::Backspace, _) if self.cursor > 0 => {
                let (a, b) = (self.byte(self.cursor - 1), self.byte(self.cursor));
                self.text.replace_range(a..b, "");
                self.cursor -= 1;
            }
            (KeyCode::Delete, _) if self.cursor < len => {
                let (a, b) = (self.byte(self.cursor), self.byte(self.cursor + 1));
                self.text.replace_range(a..b, "");
            }
            (KeyCode::Left, _) => self.cursor = self.cursor.saturating_sub(1),
            (KeyCode::Right, _) => self.cursor = (self.cursor + 1).min(len),
            (KeyCode::Backspace | KeyCode::Delete, _) => {}
            _ => return false,
        }
        true
    }
}

/// Where keys go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Focus {
    Goal,
    Tasks,
    /// Editing the selected task's prompt.
    Prompt,
    /// Writing to the agent of a task at work (D-176).
    Tell,
    /// Writing when the plan shall start (D-179).
    When,
}

/// Something clickable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Button {
    Plan,
    Run,
    /// Run it later: when, is asked.
    Later,
    /// Keep it for then.
    Queue,
    /// A paused plan: now.
    GoOn,
    /// When its limit has reset.
    Wait,
    /// Not now, and it stays.
    NotNow,
    Edit,
    Kind,
    Backend,
    Drop,
    Up,
    Down,
    Stop,
    StopAll,
    /// Write to the selected task's agent.
    Tell,
    /// Say what was written.
    Send,
    /// To the command center, where a question of an agent is answered: only
    /// there, so that what guards an answer is in one place.
    Answer,
    New,
    Copy,
    /// The plan's worktree, or the selected attempt's, in the review
    /// window (D-113, D-114).
    Review,
    /// Best-of-N: keep the selected attempt, discard the others.
    Keep,
    /// The project may run its own hooks, servers and tasks (D-131).
    Trust,
    /// It may not; the agents work without them.
    Without,
    Save,
    Cancel,
    Task(usize),
}

/// A question before the first agent starts.
struct Ask {
    check: termos_devkit::trust::Check,
    /// It is about what the project has for agents, not about its commands.
    rules: bool,
    then: Then,
}

/// What waits for the answers about what the project brings.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Then {
    Plan(String),
    Best(String, Vec<(String, usize)>),
}

/// The harness window.
pub struct HarnessApp {
    h: Harness,
    view: RunView,
    goal: Field,
    prompt: Field,
    /// What the user writes to the agent of this task.
    tell: Field,
    tells: String,
    /// When the plan shall start.
    when: Field,
    /// The plan goes to the queue: that is said when it has.
    queued: bool,
    focus: Focus,
    selected: usize,
    /// Lines the detail pane is scrolled down.
    scroll: u16,
    buttons: Vec<(TuiRect, Button)>,
    message: Option<(String, bool)>,
    ask: Option<Ask>,
    /// Since a question came up, or the keys to this window.
    calm: Calm,
    /// Something lies over a part of the window, of a question perhaps.
    covered: bool,
    started: Instant,
}

impl std::fmt::Debug for HarnessApp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HarnessApp")
    }
}

/// `s` cut to `max` columns (with `…`).
pub(crate) fn fit(s: &str, max: u16) -> String {
    let max = usize::from(max);
    if s.width() <= max {
        return s.to_owned();
    }
    let mut out = String::new();
    let mut w = 0;
    for ch in s.chars() {
        let cw = ch.width().unwrap_or(0);
        if w + cw + 1 > max {
            break;
        }
        out.push(ch);
        w += cw;
    }
    out.push('…');
    out
}

/// Word-wraps `text` to `width` columns (long words are cut).
pub fn wrap(text: &str, width: u16) -> Vec<String> {
    let width = usize::from(width.max(1));
    let mut out = Vec::new();
    for para in text.lines() {
        let mut line = String::new();
        for word in para.split(' ') {
            let w = word.width();
            if !line.is_empty() && line.width() + 1 + w > width {
                out.push(std::mem::take(&mut line));
            }
            if w > width {
                let mut chunk = String::new();
                for ch in word.chars() {
                    if chunk.width() + ch.width().unwrap_or(0) > width {
                        out.push(std::mem::take(&mut chunk));
                    }
                    chunk.push(ch);
                }
                line = chunk;
                continue;
            }
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(word);
        }
        out.push(line);
    }
    out
}

fn duration(d: Duration) -> String {
    let s = d.as_secs();
    if s >= 3600 {
        format!("{}h{:02}m", s / 3600, (s / 60) % 60)
    } else if s >= 60 {
        format!("{}m{:02}s", s / 60, s % 60)
    } else {
        format!("{s}s")
    }
}

fn tokens(n: u64) -> String {
    match n {
        0..1_000 => n.to_string(),
        1_000..1_000_000 => format!("{:.1}k", n as f64 / 1_000.0),
        _ => format!("{:.1}M", n as f64 / 1_000_000.0),
    }
}

/// What the checks said, line by line, and whether the line is about a
/// failure.
fn checks_text(ch: &Checked, mut line: impl FnMut(&str, bool)) {
    line(&ch.words(), !ch.failing.is_empty());
    for f in &ch.failing {
        if !f.new.is_empty() {
            line(&format!("fails since: {}", f.new.join(", ")), true);
        }
        if !f.before.is_empty() {
            line(&format!("failed before: {}", f.before.join(", ")), false);
        }
        if let Some(run) = &f.done.log {
            line(&format!("whole output: run {run}"), false);
        }
        for l in f.done.tail.iter().rev().take(15).rev() {
            line(l, false);
        }
    }
}

const SPINNER: [&str; 4] = ["◐", "◓", "◑", "◒"];

impl HarnessApp {
    /// The window over `h`; `goal`, when given, is planned at once.
    pub fn open(h: Harness, goal: &str) -> Self {
        let mut app = Self {
            view: h
                .view
                .lock()
                .map(|v| v.clone())
                .unwrap_or_else(|_| RunView::new()),
            h,
            goal: Field::with(goal.trim()),
            prompt: Field::default(),
            tell: Field::default(),
            tells: String::new(),
            when: Field::default(),
            queued: false,
            focus: Focus::Goal,
            selected: 0,
            scroll: 0,
            buttons: Vec::new(),
            message: None,
            ask: None,
            calm: Calm::starts(Instant::now()),
            covered: false,
            started: Instant::now(),
        };
        if !goal.trim().is_empty() {
            app.begin(Then::Plan(goal.trim().to_owned()));
        }
        app
    }

    /// The window over a plan that runs or is paused.
    pub fn show(h: Harness) -> Self {
        let mut app = Self::open(h, "");
        app.focus = Focus::Tasks;
        app
    }

    /// The window over `h`, running `prompt` as a best-of-N over `spec`
    /// (D-114).
    pub fn open_best(h: Harness, prompt: &str, spec: Vec<(String, usize)>) -> Self {
        let mut app = Self::open(h, "");
        app.goal = Field::with(prompt.trim());
        app.begin(Then::Best(prompt.to_owned(), spec));
        app
    }

    /// Starts `then`, after asking about what the project brings where that has
    /// not been answered yet.
    fn begin(&mut self, then: Then) {
        self.focus = Focus::Tasks;
        let check = self.h.trust();
        if check.unanswered() {
            self.put(check, false, then);
        } else {
            self.after_trust(then);
        }
    }

    /// Its rules are the second question.
    fn after_trust(&mut self, then: Then) {
        match self.h.rules().filter(|c| c.unanswered()) {
            Some(check) => self.put(check, true, then),
            None => self.start(then),
        }
    }

    fn put(&mut self, check: termos_devkit::trust::Check, rules: bool, then: Then) {
        self.scroll = 0;
        self.calm = Calm::starts(Instant::now());
        self.ask = Some(Ask { check, rules, then });
        self.h.asks_trust(true);
    }

    fn start(&mut self, then: Then) {
        match then {
            Then::Plan(goal) => self.h.plan(&goal),
            Then::Best(prompt, spec) => self.h.best(&prompt, spec),
        }
    }

    fn answer(&mut self, trusted: bool) {
        let Some(Ask { check, rules, then }) = self.ask.take() else {
            return;
        };
        self.h.asks_trust(false);
        // What was shown is what is trusted, not what is there by now.
        if let Err(e) = self.h.set_trust(&check, trusted) {
            self.say(format!("The answer could not be kept: {e}"), true);
        }
        if rules {
            self.start(then);
        } else {
            self.after_trust(then);
        }
    }

    /// A question is open: only its keys do anything.
    fn asking(&self) -> bool {
        self.ask.is_some() || self.view.question.is_some()
    }

    fn reviewing(&self) -> bool {
        // A helper is as its agent asked for it: that is what is said yes to.
        self.view.phase == Phase::Review && self.view.asked_by.is_none()
    }

    fn running(&self) -> bool {
        matches!(self.view.phase, Phase::Running | Phase::Planning(_))
    }

    fn paused(&self) -> bool {
        matches!(self.view.phase, Phase::Paused { .. })
    }

    fn say(&mut self, text: impl Into<String>, error: bool) {
        self.message = Some((text.into(), error));
    }

    fn edited(&mut self, r: Result<(), String>) {
        match r {
            Ok(()) => {
                self.message = None;
                self.view = self
                    .h
                    .view
                    .lock()
                    .map(|v| v.clone())
                    .unwrap_or_else(|_| RunView::new());
                self.selected = self.selected.min(self.view.tasks.len().saturating_sub(1));
            }
            Err(e) => self.say(e, true),
        }
    }

    fn act(&mut self, b: Button) -> AppEffect {
        let i = self.selected;
        match b {
            Button::Plan => {
                let goal = self.goal.text.trim().to_owned();
                if goal.is_empty() {
                    self.focus = Focus::Goal;
                    self.say("Type what should be done, then press Enter", false);
                } else if self.running() {
                    self.say("Wait for this one, or stop it (S)", true);
                } else if self.paused() {
                    self.say(
                        "This plan is not over: open another window for a new one (harness.open)",
                        true,
                    );
                } else {
                    self.selected = 0;
                    self.message = None;
                    self.begin(Then::Plan(goal));
                }
            }
            Button::Run if self.reviewing() => {
                self.h.run();
                self.message = None;
            }
            Button::Later if self.reviewing() => {
                self.when = Field::default();
                self.focus = Focus::When;
                self.message = None;
            }
            Button::Queue if self.focus == Focus::When && self.reviewing() => {
                match crate::when::read(&self.when.text) {
                    Ok(start) => {
                        self.focus = Focus::Tasks;
                        self.queued = true;
                        self.message = None;
                        self.h.queue(start);
                    }
                    Err(why) => self.say(why, true),
                }
            }
            Button::GoOn if self.paused() => self.h.go_on(),
            Button::Wait if self.paused() => self.h.wait(),
            Button::NotNow if self.paused() => {
                self.h.leave();
                self.say(
                    "It stays as it is: `plans.open` shows it, and goes on with it",
                    false,
                );
            }
            Button::Edit if self.reviewing() => {
                if let Some(t) = self.view.tasks.get(i) {
                    self.prompt = Field::with(&t.task.prompt.replace('\n', " ⏎ "));
                    self.focus = Focus::Prompt;
                }
            }
            Button::Save if self.focus == Focus::Prompt => {
                let text = self.prompt.text.replace(" ⏎ ", "\n");
                self.focus = Focus::Tasks;
                let r = self.h.edit(|p| {
                    if let Some(t) = p.tasks.get_mut(i) {
                        t.prompt = text;
                    }
                });
                self.edited(r);
            }
            Button::Trust if self.ask.is_some() => self.answer(true),
            Button::Without if self.ask.is_some() => self.answer(false),
            Button::Cancel if self.ask.is_some() => {
                self.ask = None;
                self.h.asks_trust(false);
                self.focus = Focus::Goal;
            }
            Button::Trust | Button::Without | Button::Cancel if self.view.question.is_some() => {
                self.view.question = None;
                self.h.answer(match b {
                    Button::Trust => Answer::Yes,
                    Button::Without => Answer::No,
                    _ => Answer::Cancel,
                });
            }
            Button::Trust | Button::Without => {}
            Button::Cancel => self.focus = Focus::Tasks,
            Button::Kind if self.reviewing() => {
                let r = self.h.edit(|p| {
                    if let Some(t) = p.tasks.get_mut(i) {
                        let at = TaskKind::ALL.iter().position(|k| *k == t.kind);
                        t.kind = TaskKind::ALL[at.map_or(0, |a| (a + 1) % TaskKind::ALL.len())];
                    }
                });
                self.edited(r);
            }
            Button::Backend if self.reviewing() => {
                let names: Vec<String> = crate::route::backends(self.h.config())
                    .into_iter()
                    .map(|b| b.name)
                    .collect();
                let r = self.h.edit(|p| {
                    if let Some(t) = p.tasks.get_mut(i) {
                        // Automatic, then each backend in turn.
                        t.backend = match &t.backend {
                            None => names.first().cloned(),
                            Some(b) => names
                                .iter()
                                .position(|n| n == b)
                                .and_then(|at| names.get(at + 1).cloned()),
                        };
                    }
                });
                self.edited(r);
            }
            Button::Drop if self.reviewing() => {
                let r = self.h.edit(|p| {
                    if i < p.tasks.len() {
                        let gone = p.tasks.remove(i).id;
                        for t in &mut p.tasks {
                            t.depends_on.retain(|d| *d != gone);
                        }
                    }
                });
                self.edited(r);
            }
            Button::Up | Button::Down if self.reviewing() => {
                let j = if b == Button::Up {
                    i.checked_sub(1)
                } else {
                    (i + 1 < self.view.tasks.len()).then_some(i + 1)
                };
                if let Some(j) = j {
                    let r = self.h.edit(|p| p.tasks.swap(i, j));
                    if r.is_ok() {
                        self.selected = j;
                    }
                    self.edited(r);
                }
            }
            Button::Tell if self.view.phase == Phase::Running => {
                let Some(t) = self.view.tasks.get(i) else {
                    return AppEffect::None;
                };
                match self.cannot_tell(t) {
                    None => {
                        self.tells.clone_from(&t.task.id);
                        self.tell = Field::default();
                        self.focus = Focus::Tell;
                        self.message = None;
                    }
                    Some(why) => self.say(why, true),
                }
            }
            Button::Send if self.focus == Focus::Tell => {
                let text = self.tell.text.replace(" ⏎ ", "\n");
                match self.h.tell(&self.tells, &text) {
                    Ok(()) => {
                        self.focus = Focus::Tasks;
                        self.message = None;
                    }
                    // What was written stays, to be copied.
                    Err(why) => self.say(why, true),
                }
            }
            Button::Answer => return AppEffect::Command("center.open".into()),
            Button::Stop if self.view.phase == Phase::Running => {
                if let Some(t) = self.view.tasks.get(i) {
                    self.h.stop(Some(&t.task.id));
                }
            }
            Button::StopAll if self.running() || self.paused() => self.h.stop(None),
            Button::New if !self.running() && !self.paused() => {
                self.h.clear();
                self.goal = Field::default();
                self.focus = Focus::Goal;
                self.selected = 0;
                self.message = None;
            }
            Button::Copy => {
                if let Some(r) = self.view.tasks.get(i).and_then(|t| t.result.clone()) {
                    return AppEffect::Copy(r);
                }
            }
            Button::Review => {
                let name = if self.view.best {
                    self.view.tasks.get(i).and_then(|t| t.worktree.clone())
                } else {
                    self.view.worktree.as_ref().map(|w| w.name.clone())
                };
                match name {
                    Some(n) => return AppEffect::Command(format!("worktree.review {n}")),
                    None if self.view.best => {
                        self.say(
                            "This attempt has no worktree (it failed, or was not kept)",
                            true,
                        );
                    }
                    None => {}
                }
            }
            Button::Keep => {
                let ok = self.view.best
                    && self.view.kept.is_none()
                    && matches!(self.view.phase, Phase::Finished { .. })
                    && self.view.tasks.get(i).is_some_and(|t| t.worktree.is_some());
                if ok {
                    self.h.keep(i);
                    self.say(
                        format!(
                            "Keeping {}; the other attempts' worktrees go. R reviews it.",
                            self.view.tasks[i].task.id
                        ),
                        false,
                    );
                } else {
                    self.say("Keep an attempt that finished with changes", true);
                }
            }
            Button::Task(n) => {
                self.selected = n;
                self.scroll = 0;
                if self.focus == Focus::Goal {
                    self.focus = Focus::Tasks;
                }
            }
            _ => return AppEffect::None,
        }
        AppEffect::Redraw
    }

    /// Why nothing can be told to the agent of `t`, if so.
    fn cannot_tell(&self, t: &TaskView) -> Option<&'static str> {
        match t.state {
            TaskState::Running if t.listens => None,
            TaskState::Running if !self.h.config().harness.talk => {
                Some("Agents are not talked with while they work ([harness] talk = false)")
            }
            TaskState::Running => Some(
                "Its agent cannot be told anything right now (its log says why, or its checks run)",
            ),
            TaskState::Waiting => Some("It has not begun yet"),
            _ => Some("That task is over"),
        }
    }

    /// Draws the window from `view` (the window's latest copy) as at
    /// `now`.
    fn draw(&mut self, area: TuiRect, buf: &mut Buffer, theme: &Theme, now: Instant) {
        self.buttons.clear();
        let c = &theme.colors;
        let st = |fg| tui_style(Style::new().fg(fg));
        let blank = tui_style(Style::new());
        for y in area.top()..area.bottom() {
            buf.set_string(area.x, y, " ".repeat(usize::from(area.width)), blank);
        }
        if area.width < 20 || area.height < 6 {
            buf.set_string(
                area.x,
                area.y,
                fit("Harness: too small", area.width),
                st(c.muted),
            );
            return;
        }
        let right = area.right();
        // The goal line.
        let tells = self.focus == Focus::Tell;
        let label = if tells {
            format!("Tell {} › ", self.tells)
        } else if self.focus == Focus::When {
            "Start › ".to_owned()
        } else {
            "Goal › ".to_owned()
        };
        let mut x = area.x + 1;
        buf.set_string(
            x,
            area.y,
            &label,
            tui_style(Style::new().fg(c.accent).attrs(Attrs::BOLD)),
        );
        x += label.width() as u16;
        let plan_label = "[Plan ⏎]";
        let room = right.saturating_sub(x + plan_label.width() as u16 + 2);
        let field = match self.focus {
            Focus::Prompt => &self.prompt,
            Focus::Tell => &self.tell,
            Focus::When => &self.when,
            _ => &self.goal,
        };
        let editing = self.focus != Focus::Tasks;
        self.draw_field(buf, x, area.y, room, field, editing, theme);
        if !matches!(self.focus, Focus::Goal | Focus::Tasks) {
            let bx = right.saturating_sub(plan_label.width() as u16 + 10);
            let (label, b) = if tells {
                ("[Send ⏎]", Button::Send)
            } else if self.focus == Focus::When {
                ("[Keep ⏎]", Button::Queue)
            } else {
                ("[Save ⏎]", Button::Save)
            };
            self.button(buf, bx, area.y, label, b, theme);
            self.button(buf, bx + 9, area.y, "[Esc]", Button::Cancel, theme);
        } else {
            let bx = right.saturating_sub(plan_label.width() as u16 + 1);
            self.button(buf, bx, area.y, plan_label, Button::Plan, theme);
        }
        // What is going on.
        let spin =
            SPINNER[(now.saturating_duration_since(self.started).as_millis() / 250 % 4) as usize];
        let (status, colour) = match &self.view.phase {
            _ if self.ask.as_ref().is_some_and(|a| a.rules) => (
                "This project has something to tell agents. Use it?".to_owned(),
                c.warn,
            ),
            _ if self.ask.is_some() => (
                "This project brings commands of its own. May they run?".to_owned(),
                c.warn,
            ),
            _ if let Some(q) = &self.view.question => (q.title().to_owned(), c.warn),
            Phase::Review if self.view.approval.is_some() => (
                format!(
                    "{} asks for this helper: answer in the command center (a)",
                    self.view.asked_by.as_deref().unwrap_or("An agent")
                ),
                c.warn,
            ),
            Phase::Idle => (
                "Say what should be done; a model plans it, you approve the plan.".to_owned(),
                c.muted,
            ),
            Phase::Planning(by) if by.is_empty() => (format!("{spin} Planning…"), c.accent),
            Phase::Planning(by) => (format!("{spin} Planning with {by}…"), c.accent),
            Phase::Review => (
                format!(
                    "Plan: {} · {} tasks — change them if you like, then Run (r)",
                    if self.view.summary.is_empty() {
                        &self.view.goal
                    } else {
                        &self.view.summary
                    },
                    self.view.tasks.len()
                ),
                c.fg,
            ),
            Phase::Running if let Some(command) = &self.view.setting_up => (
                format!("{spin} Setting up the plan's worktree: {command}"),
                c.accent,
            ),
            Phase::Running if self.view.checking => (
                format!("{spin} Checking the result: the project's checks on all of it"),
                c.accent,
            ),
            Phase::Running => {
                let done = self
                    .view
                    .tasks
                    .iter()
                    .filter(|t| t.state.is_final())
                    .count();
                (
                    format!(
                        "{spin} Running: {done} of {} finished",
                        self.view.tasks.len()
                    ),
                    c.accent,
                )
            }
            Phase::Finished { failed: 0 } if self.view.failing() => (
                format!(
                    "! Done: {} finished, but the checks fail{}",
                    crate::runner::all_tasks(self.view.tasks.len()),
                    self.result_on()
                ),
                c.warn,
            ),
            Phase::Finished { failed: 0 } => (
                format!(
                    "✓ Done: {} finished{}{}",
                    crate::runner::all_tasks(self.view.tasks.len()),
                    self.not_checked(),
                    self.result_on()
                ),
                c.accent,
            ),
            Phase::Finished { failed } => (
                format!(
                    "Finished: {failed} of {} tasks did not finish{}{}",
                    self.view.tasks.len(),
                    self.not_checked(),
                    self.result_on()
                ),
                c.warn,
            ),
            Phase::Paused {
                why,
                until: Some(until),
                waits: true,
            } => (
                format!("◷ {why}: goes on at {}", crate::when::at(*until)),
                c.muted,
            ),
            Phase::Paused { why, until, .. } => {
                let could = until.map(|t| format!(" (resets {})", crate::when::at(t)));
                let could = could.unwrap_or_default();
                (format!("‖ Stopped in the middle: {why}{could}"), c.warn)
            }
            Phase::Failed(why) => (why.clone(), c.error),
        };
        let t = self.view.tokens();
        let cost = if t.total() > 0 || self.view.spent > 0.0 {
            format!("{} tokens · API ${:.2}", tokens(t.total()), self.view.spent)
        } else {
            String::new()
        };
        let cost_w = cost.width() as u16;
        buf.set_string(
            area.x + 1,
            area.y + 1,
            fit(&status, area.width.saturating_sub(cost_w + 3)),
            st(colour),
        );
        if !cost.is_empty() {
            buf.set_string(
                right.saturating_sub(cost_w + 1),
                area.y + 1,
                &cost,
                st(c.muted),
            );
        }
        buf.set_string(
            area.x,
            area.y + 2,
            "─".repeat(usize::from(area.width)),
            st(c.border),
        );
        // The tasks and the selected one.
        let body = TuiRect::new(
            area.x,
            area.y + 3,
            area.width,
            area.height.saturating_sub(4),
        );
        let wide = area.width >= 80;
        let list_w = if wide {
            (area.width * 2 / 5).max(36)
        } else {
            area.width
        };
        let list = TuiRect::new(
            body.x,
            body.y,
            list_w,
            if wide {
                body.height
            } else {
                body.height.min(self.view.tasks.len() as u16 + 1)
            },
        );
        if self.asking() {
            self.draw_question(buf, body, theme);
            self.draw_footer(
                buf,
                TuiRect::new(area.x, area.bottom() - 1, area.width, 1),
                theme,
            );
            return;
        }
        self.draw_tasks(buf, list, theme, now);
        let detail = if wide {
            for y in body.top()..body.bottom() {
                buf.set_string(body.x + list_w, y, "│", st(c.border));
            }
            TuiRect::new(
                body.x + list_w + 2,
                body.y,
                area.width.saturating_sub(list_w + 3),
                body.height,
            )
        } else {
            TuiRect::new(
                body.x + 1,
                list.bottom() + 1,
                area.width.saturating_sub(2),
                body.height.saturating_sub(list.height + 1),
            )
        };
        self.draw_detail(buf, detail, theme, now);
        self.draw_footer(
            buf,
            TuiRect::new(area.x, area.bottom() - 1, area.width, 1),
            theme,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_field(
        &self,
        buf: &mut Buffer,
        x: u16,
        y: u16,
        room: u16,
        f: &Field,
        editing: bool,
        theme: &Theme,
    ) {
        let c = &theme.colors;
        if f.text.is_empty() && !editing {
            let (shown, colour) = if self.view.goal.is_empty() {
                ("(press Tab to type a goal)", c.muted)
            } else {
                (self.view.goal.as_str(), c.fg)
            };
            buf.set_string(x, y, fit(shown, room), tui_style(Style::new().fg(colour)));
            return;
        }
        // Scroll so the cursor shows.
        let chars: Vec<char> = f.text.chars().collect();
        let room_chars = usize::from(room.max(1)) - 1;
        let start = f.cursor.saturating_sub(room_chars);
        let shown: String = chars[start..].iter().take(room_chars + 1).collect();
        buf.set_string(x, y, fit(&shown, room), tui_style(Style::new().fg(c.fg)));
        if editing {
            let before: String = chars[start..f.cursor].iter().collect();
            let cx = x + before.width() as u16;
            if cx < x + room {
                let under = chars.get(f.cursor).copied().unwrap_or(' ');
                buf.set_string(
                    cx,
                    y,
                    under.to_string(),
                    tui_style(Style::new().fg(c.fg).attrs(Attrs::REVERSE)),
                );
            }
        }
    }

    fn button(
        &mut self,
        buf: &mut Buffer,
        x: u16,
        y: u16,
        label: &str,
        b: Button,
        theme: &Theme,
    ) -> u16 {
        let w = label.width() as u16;
        buf.set_string(x, y, label, tui_style(theme.overlay_key));
        self.buttons.push((TuiRect::new(x, y, w, 1), b));
        x + w + 1
    }

    /// What the project would run, and what each answer means.
    fn draw_question(&mut self, buf: &mut Buffer, r: TuiRect, theme: &Theme) {
        let c = &theme.colors;
        let (text, muted) = (Style::new().fg(c.fg), Style::new().fg(c.muted));
        let w = r.width.saturating_sub(2);
        let shown = termos_devkit::trust::shown;
        let (what, means) = if let Some(Ask {
            check, rules: true, ..
        }) = &self.ask
        {
            (
                check.items.iter().map(|i| format!("• {}", i.what)).collect(),
                [
                    "It is text that tells agents how to work here. What they may do stays the same.",
                    "Yes: TermOS gives it to the agents that do not read it by themselves.",
                    "No: those work without it. Your answer counts also when the text changes; `termos trust --forget` makes TermOS ask again.",
                ]
                .map(str::to_owned),
            )
        } else if let Some(Ask { check, .. }) = &self.ask {
            (
                check
                    .open()
                    .iter()
                    .map(|i| format!("• {}: {}", i.file, shown(&i.what)))
                    .collect::<Vec<_>>(),
                [
                    "Yes: agents work here as they do when you start them, with all of this.",
                    "No: they work without it. An AGENTS.md or CLAUDE.md is no part of this.",
                    "Programs these start in turn are not listed. TermOS asks again when any of it changes.",
                ]
                .map(str::to_owned),
            )
        } else if let Some(q) = &self.view.question {
            let missing = q.missing.iter().map(|m| format!("• none for {}", shown(m)));
            let commands = q.commands.iter().map(|m| format!("  {}", shown(m)));
            (
                missing.chain(commands).collect(),
                [
                    q.means().to_owned(),
                    "Yes: they run, in this plan and in later ones here.".to_owned(),
                    format!(
                        "No: {}. `termos trust --forget` makes TermOS ask again.",
                        q.without()
                    ),
                ],
            )
        } else {
            return;
        };
        let mut lines: Vec<(String, Style)> = Vec::new();
        for s in &what {
            for l in wrap(s, w) {
                lines.push((l, text));
            }
        }
        lines.push((String::new(), muted));
        for s in &means {
            for l in wrap(s, w) {
                lines.push((l, muted));
            }
        }
        let max = lines.len().saturating_sub(usize::from(r.height)) as u16;
        self.scroll = self.scroll.min(max);
        for (row, (l, style)) in lines
            .iter()
            .skip(usize::from(self.scroll))
            .take(usize::from(r.height))
            .enumerate()
        {
            buf.set_string(r.x + 1, r.y + row as u16, fit(l, w), tui_style(*style));
        }
    }

    fn draw_tasks(&mut self, buf: &mut Buffer, r: TuiRect, theme: &Theme, now: Instant) {
        let c = &theme.colors;
        if self.view.tasks.is_empty() {
            if r.height > 0 {
                let hint = match self.view.phase {
                    Phase::Planning(_) => "The plan appears here.",
                    _ => "No plan yet.",
                };
                buf.set_string(
                    r.x + 1,
                    r.y,
                    fit(hint, r.width.saturating_sub(2)),
                    tui_style(Style::new().fg(c.muted)),
                );
            }
            return;
        }
        let spin =
            SPINNER[(now.saturating_duration_since(self.started).as_millis() / 250 % 4) as usize];
        // Keep the selection in view.
        let height = usize::from(r.height);
        let first = self.selected.saturating_sub(height.saturating_sub(1));
        for (row, (i, t)) in self
            .view
            .tasks
            .iter()
            .enumerate()
            .skip(first)
            .take(height)
            .enumerate()
        {
            let y = r.y + row as u16;
            let (glyph, colour) = match &t.state {
                TaskState::Waiting => ("○", c.muted),
                TaskState::Running if !t.asks.is_empty() => ("?", c.warn),
                TaskState::Running => (spin, c.accent),
                TaskState::Done if t.failing() => ("!", c.warn),
                TaskState::Done => ("✓", c.accent),
                TaskState::Failed(_) => ("✗", c.error),
                TaskState::Skipped(_) => ("–", c.muted),
                TaskState::Stopped => ("■", c.warn),
            };
            let who =
                t.by.clone()
                    .or_else(|| t.route.first().map(|ch| ch.describe()))
                    .unwrap_or_else(|| "no backend".into());
            let time = t.elapsed(now).map(duration).unwrap_or_default();
            let line = format!(
                "{} {:<3} {:<11} {}",
                glyph,
                t.task.id,
                t.task.kind.name(),
                t.task.title
            );
            let sel = i == self.selected;
            let base = if sel {
                theme.selection
            } else {
                Style::new().fg(c.fg)
            };
            buf.set_string(r.x, y, " ".repeat(usize::from(r.width)), tui_style(base));
            let left_w = r.width.saturating_sub(1);
            buf.set_string(r.x + 1, y, fit(&line, left_w), tui_style(base));
            buf.set_string(
                r.x + 1,
                y,
                glyph,
                tui_style(if sel { base } else { Style::new().fg(colour) }),
            );
            let mut tail = format!("{}  {}", fit(&who, 26), time);
            if t.failing() {
                let how = match t.state {
                    TaskState::Done => "checks fail".to_owned(),
                    _ => format!("checks ✗ {}", t.checked.as_ref().map_or(0, |c| c.rounds)),
                };
                tail = format!("{how}  {tail}");
            }
            if !t.asks.is_empty() {
                tail = format!("asks you  {tail}");
            }
            if self.view.best {
                // What each attempt did, side by side (D-114).
                let mut parts = Vec::new();
                if let Some((a, r, f)) = t.changes {
                    parts.push(format!("+{a} -{r} {f}f"));
                }
                if t.held.is_some() {
                    parts.push("not committed".to_owned());
                }
                if let Some(ch) = &t.check {
                    let mark = match ch.result {
                        CheckResult::Passed => "tests ✓",
                        CheckResult::Failed => "tests ✗",
                        CheckResult::NoTests => "no tests",
                    };
                    parts.push(mark.to_owned());
                }
                if self.view.kept == Some(i) {
                    parts.push("★ kept".to_owned());
                }
                if !parts.is_empty() {
                    tail = format!("{}  {tail}", parts.join("  "));
                }
            }
            let tw = tail.width() as u16;
            let used = line.width() as u16 + 3;
            if used + tw < r.width {
                buf.set_string(
                    r.right().saturating_sub(tw + 1),
                    y,
                    &tail,
                    tui_style(if sel { base } else { Style::new().fg(c.muted) }),
                );
            }
            self.buttons
                .push((TuiRect::new(r.x, y, r.width, 1), Button::Task(i)));
        }
    }

    fn draw_detail(&mut self, buf: &mut Buffer, r: TuiRect, theme: &Theme, now: Instant) {
        let c = &theme.colors;
        if r.width < 10 || r.height == 0 {
            return;
        }
        let mut lines: Vec<(String, Style)> = Vec::new();
        let head = |s: &str| (s.to_owned(), Style::new().fg(c.accent).attrs(Attrs::BOLD));
        let text = Style::new().fg(c.fg);
        let muted = Style::new().fg(c.muted);
        let w = r.width;
        let push_wrapped = |lines: &mut Vec<(String, Style)>, s: &str, style: Style| {
            for l in wrap(s, w) {
                lines.push((l, style));
            }
        };
        // About the run as a whole, above the task selected.
        for n in &self.view.notes {
            push_wrapped(&mut lines, &format!("note: {n}"), Style::new().fg(c.warn));
        }
        if !self.view.notes.is_empty() {
            lines.push((String::new(), text));
        }
        if let Some(ch) = self.view.checked.as_ref().filter(|c| !c.failing.is_empty()) {
            lines.push(head("The checks fail on the result"));
            checks_text(ch, |l, loud| {
                let style = if loud { Style::new().fg(c.warn) } else { muted };
                push_wrapped(&mut lines, l, style);
            });
            lines.push((String::new(), text));
        }
        match self.view.tasks.get(self.selected) {
            None => {
                if let Some(raw) = &self.view.raw_plan {
                    lines.push(head("The planner answered"));
                    push_wrapped(&mut lines, raw, muted);
                } else if self.view.phase == Phase::Idle {
                    for s in [
                        "Type a goal and press Enter. A planning model splits it into tasks of these kinds,",
                        "and each goes to the backend that suits it: Claude Code or Codex under your plans first,",
                        "API models by your settings or when a plan's limit is reached.",
                        "",
                        "In a git repository each task that changes files works in a worktree of its own, at once,",
                        "and the result lands on a branch to review; elsewhere they run one at a time.",
                        "`termos harness status` shows where each kind goes.",
                    ] {
                        push_wrapped(&mut lines, s, muted);
                    }
                    lines.push((String::new(), muted));
                    for k in TaskKind::ALL {
                        push_wrapped(
                            &mut lines,
                            &format!("{} — {}", k.name(), k.describe()),
                            muted,
                        );
                    }
                }
            }
            Some(t) => {
                lines.push(head(&format!(
                    "{} · {} · {}",
                    t.task.id,
                    t.task.kind.name(),
                    t.task.title
                )));
                let mut facts = Vec::new();
                if !t.task.depends_on.is_empty() {
                    facts.push(format!("after {}", t.task.depends_on.join(", ")));
                }
                if t.task.kind.writes() {
                    facts.push("changes files".into());
                } else {
                    facts.push("read-only".into());
                }
                if let Some(b) = &t.task.backend {
                    facts.push(format!("you chose {b}"));
                }
                if let Some(e) = t.elapsed(now) {
                    facts.push(duration(e));
                }
                if t.tokens.total() > 0 {
                    facts.push(format!("{} tokens", tokens(t.tokens.total())));
                }
                if let Some(cost) = t.cost {
                    facts.push(format!("${cost:.4}"));
                } else if let Some(e) = t.estimate {
                    facts.push(format!("≈${e:.4} under your plan"));
                }
                push_wrapped(&mut lines, &facts.join(" · "), muted);
                match &t.state {
                    TaskState::Failed(why) => push_wrapped(
                        &mut lines,
                        &format!("Failed: {why}"),
                        Style::new().fg(c.error),
                    ),
                    TaskState::Skipped(why) => push_wrapped(
                        &mut lines,
                        &format!("Not run: {why}"),
                        Style::new().fg(c.warn),
                    ),
                    _ => {}
                }
                if let Some((q, _)) = t.asks.first() {
                    lines.push((String::new(), text));
                    // Without its model.
                    let who = t.by.as_deref().and_then(|b| b.split(['·', '(']).next());
                    let who = who.map_or("Its agent", str::trim);
                    lines.push(head(&format!("{who} asks whether it may")));
                    push_wrapped(&mut lines, q.text(), Style::new().fg(c.warn));
                    for (label, more) in q.more() {
                        let all = match more.is_empty() {
                            true => format!("· {label}"),
                            false => format!("· {label}: {more}"),
                        };
                        push_wrapped(&mut lines, &all, muted);
                    }
                    if let Some(left) = q.until().map(|u| u.saturating_duration_since(now)) {
                        let left = left.as_secs().div_ceil(60);
                        push_wrapped(
                            &mut lines,
                            &format!(
                                "Answer in the command center (a). Without an answer it is refused in {left} min."
                            ),
                            muted,
                        );
                    }
                }
                if !t.told.is_empty() {
                    lines.push((String::new(), text));
                    lines.push(head("You told it"));
                    for told in &t.told {
                        let how = match (told.read, t.state.is_final()) {
                            (true, _) => "read",
                            (false, false) => "not read yet",
                            (false, true) => "never read",
                        };
                        push_wrapped(&mut lines, &format!("{} ({how})", told.text), text);
                    }
                }
                lines.push((String::new(), text));
                lines.push(head(match (&t.state, &t.by) {
                    (TaskState::Running, _) => "Running on",
                    (TaskState::Done, _) => "Done by",
                    (_, Some(_)) => "Tried",
                    (_, None) => "Goes to",
                }));
                let who = t.by.clone().unwrap_or_else(|| t.route.explain());
                push_wrapped(&mut lines, &who, text);
                for tried in &t.tried {
                    push_wrapped(&mut lines, &format!("✗ {tried}"), Style::new().fg(c.warn));
                }
                if let Some(ch) = &t.checked {
                    lines.push((String::new(), text));
                    lines.push(head(&match (&t.state, t.failing()) {
                        (TaskState::Done, true) => {
                            format!("Merged, though its checks fail after {} runs", ch.rounds)
                        }
                        _ => "Checks".to_owned(),
                    }));
                    checks_text(ch, |l, loud| {
                        let style = if loud { Style::new().fg(c.warn) } else { muted };
                        push_wrapped(&mut lines, l, style);
                    });
                }
                if let Some((a, r, f)) = t.changes {
                    lines.push((String::new(), text));
                    lines.push(head("Changes"));
                    let at = t
                        .worktree
                        .as_deref()
                        .map(|w| format!(" · worktree {w} (R reviews it)"))
                        .unwrap_or_default();
                    push_wrapped(
                        &mut lines,
                        &format!("+{a} -{r} in {f} file{}{at}", if f == 1 { "" } else { "s" }),
                        text,
                    );
                    if let Some(held) = &t.held {
                        push_wrapped(&mut lines, held, Style::new().fg(c.warn));
                    }
                }
                if let Some(ch) = &t.check {
                    lines.push((String::new(), text));
                    lines.push(head(&format!("Tests {}: {}", ch.result.word(), ch.command)));
                    if ch.log.is_some() {
                        push_wrapped(&mut lines, ch.whole().trim(), muted);
                    }
                    push_wrapped(&mut lines, &ch.output, muted);
                }
                lines.push((String::new(), text));
                lines.push(head("Prompt"));
                push_wrapped(&mut lines, &t.task.prompt, text);
                if !t.log.is_empty() {
                    lines.push((String::new(), text));
                    lines.push(head("What it did"));
                    for l in t
                        .log
                        .iter()
                        .rev()
                        .take(40)
                        .collect::<Vec<_>>()
                        .into_iter()
                        .rev()
                    {
                        push_wrapped(&mut lines, l, muted);
                    }
                }
                if let Some(res) = &t.result {
                    lines.push((String::new(), text));
                    lines.push(head("Answer"));
                    push_wrapped(&mut lines, res, text);
                }
            }
        }
        let max_scroll = lines.len().saturating_sub(usize::from(r.height)) as u16;
        self.scroll = self.scroll.min(max_scroll);
        for (row, (l, style)) in lines
            .iter()
            .skip(usize::from(self.scroll))
            .take(usize::from(r.height))
            .enumerate()
        {
            buf.set_string(r.x, r.y + row as u16, fit(l, r.width), tui_style(*style));
        }
    }

    fn selects(&self, is: impl Fn(&TaskView) -> bool) -> bool {
        self.view.tasks.get(self.selected).is_some_and(is)
    }

    fn draw_footer(&mut self, buf: &mut Buffer, r: TuiRect, theme: &Theme) {
        let y = r.y;
        let mut x = r.x + 1;
        if let Some((m, error)) = self.message.clone() {
            let colour = if error {
                theme.colors.error
            } else {
                theme.colors.fg
            };
            buf.set_string(
                x,
                y,
                fit(&m, r.width.saturating_sub(2)),
                tui_style(Style::new().fg(colour)),
            );
            return;
        }
        let buttons: &[(&str, Button)] = match (&self.view.phase, self.focus) {
            _ if self.ask.as_ref().is_some_and(|a| a.rules) => &[
                ("Yes, use it y", Button::Trust),
                ("No, without n", Button::Without),
                ("Cancel Esc", Button::Cancel),
            ],
            _ if self.ask.is_some() => &[
                ("Yes, trust it y", Button::Trust),
                ("No, without n", Button::Without),
                ("Cancel Esc", Button::Cancel),
            ],
            _ if self.view.question.is_some() => &[
                ("Yes, without a sandbox y", Button::Trust),
                ("No n", Button::Without),
                ("Do not run Esc", Button::Cancel),
            ],
            (_, Focus::Prompt) => &[("Save ⏎", Button::Save), ("Cancel Esc", Button::Cancel)],
            (_, Focus::Tell) => &[("Send ⏎", Button::Send), ("Cancel Esc", Button::Cancel)],
            (_, Focus::When) => &[
                ("Keep for later ⏎", Button::Queue),
                ("Cancel Esc", Button::Cancel),
            ],
            (Phase::Paused { waits: true, .. }, _) => &[
                ("Go on now g", Button::GoOn),
                ("Stop it S", Button::StopAll),
            ],
            (Phase::Paused { until: Some(_), .. }, _) => &[
                ("Go on now g", Button::GoOn),
                ("Wait for it w", Button::Wait),
                ("Not now n", Button::NotNow),
                ("Stop it S", Button::StopAll),
            ],
            (Phase::Paused { .. }, _) => &[
                ("Go on g", Button::GoOn),
                ("Not now n", Button::NotNow),
                ("Stop it S", Button::StopAll),
            ],
            (Phase::Review, _) if self.view.approval.is_some() => &[("Answer a", Button::Answer)],
            (Phase::Review, _) => &[
                ("Run r", Button::Run),
                ("Later w", Button::Later),
                ("Edit e", Button::Edit),
                ("Kind t", Button::Kind),
                ("Backend b", Button::Backend),
                ("Drop d", Button::Drop),
                ("↑ K", Button::Up),
                ("↓ J", Button::Down),
                ("New n", Button::New),
            ],
            (Phase::Running, _) if self.selects(|t| !t.asks.is_empty()) => &[
                ("Answer a", Button::Answer),
                ("Tell it m", Button::Tell),
                ("Stop task s", Button::Stop),
                ("Stop all S", Button::StopAll),
            ],
            (Phase::Running, _) if self.selects(|t| t.listens) => &[
                ("Tell it m", Button::Tell),
                ("Stop task s", Button::Stop),
                ("Stop all S", Button::StopAll),
            ],
            (Phase::Running | Phase::Planning(_), _) => &[
                ("Stop task s", Button::Stop),
                ("Stop all S", Button::StopAll),
            ],
            (Phase::Finished { .. }, _) if self.view.best && self.view.kept.is_none() => &[
                ("Keep ⏎", Button::Keep),
                ("Review R", Button::Review),
                ("New n", Button::New),
            ],
            (Phase::Finished { .. }, _) if self.view.best => &[
                ("Review R", Button::Review),
                ("New n", Button::New),
                ("Copy answer c", Button::Copy),
            ],
            (Phase::Finished { .. }, _) if self.view.worktree.is_some() => &[
                ("Review the result R", Button::Review),
                ("New n", Button::New),
                ("Copy answer c", Button::Copy),
            ],
            (Phase::Finished { .. }, _) => {
                &[("New n", Button::New), ("Copy answer c", Button::Copy)]
            }
            (Phase::Idle | Phase::Failed(_), _) => &[("Plan ⏎", Button::Plan)],
        };
        for (label, b) in buttons {
            let text = format!("[{label}]");
            if x + text.width() as u16 >= r.right() {
                break;
            }
            x = self.button(buf, x, y, &text, *b, theme);
        }
        let hint = match self.focus {
            _ if self.asking() => "",
            Focus::When => "empty: when it is its turn · 22:30 · in 2h · mon 9:00",
            Focus::Goal => "Tab: tasks · q: close",
            _ => "Tab: goal · q: close",
        };
        let hw = hint.width() as u16;
        if x + hw + 1 < r.right() {
            buf.set_string(r.right() - hw - 1, y, hint, tui_style(theme.overlay_muted));
        }
    }
}

impl HarnessApp {
    /// What of the checks is missing, for the status line: " · unchecked".
    fn not_checked(&self) -> String {
        self.view
            .not_checked()
            .map(|n| format!(" · {n}"))
            .unwrap_or_default()
    }

    /// Where the result is, for the status line: " · on termos/plan-…".
    fn result_on(&self) -> String {
        if self.view.best {
            return match self.view.kept.and_then(|k| self.view.tasks.get(k)) {
                Some(t) => format!(" · kept {} (R reviews it)", t.task.id),
                None => " · ⏎ keeps the selected attempt, R reviews it".to_owned(),
            };
        }
        self.view
            .worktree
            .as_ref()
            .map(|w| format!(" · on {} (R reviews it)", w.branch))
            .unwrap_or_default()
    }
}

/// The plan goes on without its window (D-179).
impl Drop for HarnessApp {
    fn drop(&mut self) {
        self.h.unplaced();
    }
}

impl App for HarnessApp {
    fn title(&self) -> String {
        if self.view.goal.is_empty() {
            "Harness".into()
        } else {
            format!("Harness · {}", fit(&self.view.goal, 40))
        }
    }

    fn icon(&self) -> Icon {
        Icon::Agent
    }

    fn busy(&self) -> bool {
        self.running()
    }

    fn attention(&self) -> Option<AppAttention> {
        self.h.view.lock().ok()?.attention()
    }

    fn seen(&mut self) {
        self.h.seen();
    }

    fn focused(&mut self) {
        self.calm = Calm::starts(Instant::now());
    }

    fn covered(&mut self, covered: bool) {
        // Free again, the question counts from now.
        if std::mem::replace(&mut self.covered, covered) && !covered {
            self.calm = Calm::starts(Instant::now());
        }
    }

    fn placed(&mut self, place: &Place) {
        self.h.placed(place);
    }

    fn catch_up(&mut self) {
        let new = self.h.view.lock().ok().and_then(|v| {
            let new = v.generation != self.view.generation;
            new.then(|| v.clone())
        });
        if let Some(v) = new {
            if v.question != self.view.question {
                self.calm = Calm::starts(Instant::now());
            }
            self.view = v;
            if self.queued && self.view.phase == Phase::Idle {
                self.queued = false;
                self.goal = Field::default();
                self.focus = Focus::Goal;
                self.say(
                    "Kept for later: `plans.open` shows what waits, and in which order",
                    false,
                );
            }
        }
        self.selected = self.selected.min(self.view.tasks.len().saturating_sub(1));
    }

    fn set_waker(&mut self, waker: AppWaker) {
        self.h.set_waker(waker);
    }

    fn deadline(&self) -> Option<Instant> {
        // The spinner and the clocks move only while something runs.
        self.running()
            .then(|| Instant::now() + Duration::from_millis(250))
    }

    fn on_timer(&mut self, _now: Instant) -> AppEffect {
        AppEffect::Redraw
    }

    fn handle_paste(&mut self, text: &str) -> AppEffect {
        if self.asking() {
            return AppEffect::None;
        }
        let one_line = text.replace(['\r', '\n'], " ");
        match self.focus {
            Focus::Goal => self.goal.insert(&one_line),
            Focus::Prompt => self.prompt.insert(&one_line),
            // Lines count here: what is pasted can be an error, or code.
            Focus::Tell => {
                let lines = text
                    .trim_end()
                    .replace("\r\n", "\n")
                    .replace(['\r', '\n'], " ⏎ ");
                self.tell.insert(&lines);
            }
            Focus::When => self.when.insert(&one_line),
            Focus::Tasks => {
                self.focus = Focus::Goal;
                self.goal.insert(&one_line);
            }
        }
        AppEffect::Redraw
    }

    fn handle_key(&mut self, k: KeyEvent) -> AppEffect {
        self.message = None;
        let calm = self.calm.key(Instant::now());
        if self.asking() {
            return match k.code {
                // It may be a letter of a goal that is being typed.
                KeyCode::Char('y' | 'n') if !calm || self.covered => {
                    self.say("This has just come up: read it, then press again", false);
                    AppEffect::Redraw
                }
                KeyCode::Char('y') if k.mods.is_empty() => self.act(Button::Trust),
                KeyCode::Char('n') if k.mods.is_empty() => self.act(Button::Without),
                KeyCode::Esc => self.act(Button::Cancel),
                KeyCode::Down | KeyCode::PageDown => {
                    self.scroll = self.scroll.saturating_add(3);
                    AppEffect::Redraw
                }
                KeyCode::Up | KeyCode::PageUp => {
                    self.scroll = self.scroll.saturating_sub(3);
                    AppEffect::Redraw
                }
                _ => AppEffect::None,
            };
        }
        match self.focus {
            Focus::Goal => match k.code {
                KeyCode::Enter => return self.act(Button::Plan),
                KeyCode::Esc | KeyCode::Tab | KeyCode::BackTab => {
                    self.focus = Focus::Tasks;
                    return AppEffect::Redraw;
                }
                _ => {
                    return if self.goal.key(k) {
                        AppEffect::Redraw
                    } else {
                        AppEffect::None
                    };
                }
            },
            Focus::Prompt => match k.code {
                KeyCode::Enter => return self.act(Button::Save),
                KeyCode::Esc => return self.act(Button::Cancel),
                _ => {
                    return if self.prompt.key(k) {
                        AppEffect::Redraw
                    } else {
                        AppEffect::None
                    };
                }
            },
            Focus::Tell => match k.code {
                KeyCode::Enter => return self.act(Button::Send),
                KeyCode::Esc => return self.act(Button::Cancel),
                _ => {
                    return if self.tell.key(k) {
                        AppEffect::Redraw
                    } else {
                        AppEffect::None
                    };
                }
            },
            Focus::When => match k.code {
                KeyCode::Enter => return self.act(Button::Queue),
                KeyCode::Esc => return self.act(Button::Cancel),
                _ => {
                    return if self.when.key(k) {
                        AppEffect::Redraw
                    } else {
                        AppEffect::None
                    };
                }
            },
            Focus::Tasks => {}
        }
        let n = self.view.tasks.len();
        match k.code {
            KeyCode::Char('q') if k.mods.is_empty() => return AppEffect::Close,
            KeyCode::Tab | KeyCode::BackTab | KeyCode::Char('/') => self.focus = Focus::Goal,
            KeyCode::Up | KeyCode::Char('k') => {
                self.selected = self.selected.saturating_sub(1);
                self.scroll = 0;
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if self.selected + 1 < n {
                    self.selected += 1;
                    self.scroll = 0;
                }
            }
            KeyCode::PageDown => self.scroll = self.scroll.saturating_add(10),
            KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(10),
            KeyCode::Char('r') => return self.act(Button::Run),
            KeyCode::Char('g') => return self.act(Button::GoOn),
            KeyCode::Char('w') if self.paused() => return self.act(Button::Wait),
            KeyCode::Char('w') => return self.act(Button::Later),
            KeyCode::Char('n') if self.paused() => return self.act(Button::NotNow),
            KeyCode::Char('e') => return self.act(Button::Edit),
            KeyCode::Char('t') => return self.act(Button::Kind),
            KeyCode::Char('b') => return self.act(Button::Backend),
            KeyCode::Char('d') => return self.act(Button::Drop),
            KeyCode::Char('K') => return self.act(Button::Up),
            KeyCode::Char('J') => return self.act(Button::Down),
            KeyCode::Char('m') => return self.act(Button::Tell),
            KeyCode::Char('a')
                if self.view.approval.is_some() || self.selects(|t| !t.asks.is_empty()) =>
            {
                return self.act(Button::Answer);
            }
            KeyCode::Char('s') => return self.act(Button::Stop),
            KeyCode::Char('S') => return self.act(Button::StopAll),
            KeyCode::Char('n') => return self.act(Button::New),
            KeyCode::Char('c') => return self.act(Button::Copy),
            KeyCode::Char('R') => return self.act(Button::Review),
            KeyCode::Enter
                if self.view.best && matches!(self.view.phase, Phase::Finished { .. }) =>
            {
                return self.act(Button::Keep);
            }
            KeyCode::Enter if matches!(self.view.phase, Phase::Idle | Phase::Failed(_)) => {
                return self.act(Button::Plan);
            }
            _ => return AppEffect::None,
        }
        AppEffect::Redraw
    }

    fn handle_mouse(&mut self, ev: MouseEvent) -> AppEffect {
        match ev.kind {
            MouseKind::Down(MouseButton::Left) => {
                let hit = self
                    .buttons
                    .iter()
                    .rev()
                    .find(|(r, _)| {
                        ev.x >= r.x && ev.x < r.right() && ev.y >= r.y && ev.y < r.bottom()
                    })
                    .map(|(_, b)| *b);
                match hit {
                    Some(b) => self.act(b),
                    None if ev.y == 0 => {
                        self.focus = Focus::Goal;
                        AppEffect::Redraw
                    }
                    None => AppEffect::None,
                }
            }
            MouseKind::ScrollDown => {
                self.scroll = self.scroll.saturating_add(3);
                AppEffect::Redraw
            }
            MouseKind::ScrollUp => {
                self.scroll = self.scroll.saturating_sub(3);
                AppEffect::Redraw
            }
            _ => AppEffect::None,
        }
    }

    fn render(&mut self, area: TuiRect, buf: &mut Buffer, theme: &Theme) {
        self.draw(area, buf, theme, Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_field_edits_text() {
        let mut f = Field::default();
        for c in "héllo".chars() {
            assert!(f.key(KeyEvent::ch(c)));
        }
        f.key(KeyEvent::plain(KeyCode::Left));
        f.key(KeyEvent::plain(KeyCode::Backspace));
        assert_eq!(f.text, "hélo");
        f.key(KeyEvent::plain(KeyCode::Home));
        f.key(KeyEvent::plain(KeyCode::Delete));
        assert_eq!(f.text, "élo");
        f.key(KeyEvent::plain(KeyCode::End));
        f.insert(" world");
        f.key(KeyEvent::ctrl('u'));
        assert_eq!((f.text.as_str(), f.cursor), ("", 0));
        assert!(!f.key(KeyEvent::plain(KeyCode::Enter)));
    }

    use std::sync::Arc;

    use crate::backends::{Program, Programs};
    use crate::events::Tokens;
    use crate::plan::Plan;
    use crate::runner::Context;
    use termos_core::config::Config;
    use termos_core::config::harness::BackendKind;

    /// Claude Code is there; Codex is not.
    struct OnlyClaude;

    impl Programs for OnlyClaude {
        fn cli(&self, kind: BackendKind, _: Option<&str>) -> Result<Program, String> {
            match kind {
                BackendKind::Claude => Ok(Program {
                    path: "/opt/claude".into(),
                    ..Program::default()
                }),
                _ => Err("not installed".into()),
            }
        }
    }

    fn app(dir: &std::path::Path) -> HarnessApp {
        let config = Config::parse(
            "[harness.backends.claude]\nmodels = { frontier = \"fixture-big\", fast = \"fixture-small\" }\n",
            std::path::Path::new("c.toml"),
        )
        .expect("config");
        let h = Harness::start(Context {
            config,
            programs: Arc::new(OnlyClaude),
            api: None,
            state_dir: dir.join("state"),
            data_dir: None,
            sandbox: None,
            list: None,
            plans: None,
            journal: None,
            project: dir.to_owned(),
        })
        .expect("start");
        let plan: Plan = serde_json::from_value(serde_json::json!({
            "goal": "add retries to the client", "summary": "Retry failed requests",
            "tasks": [
                {"id": "t1", "kind": "search", "title": "Find the HTTP calls", "prompt": "Find every place the client sends a request."},
                {"id": "t2", "kind": "coding", "title": "Add retries", "prompt": "Retry failed requests three times with backoff.", "depends_on": ["t1"]},
                {"id": "t3", "kind": "review", "title": "Review the change", "prompt": "Review the retry change for bugs.", "depends_on": ["t2"]}
            ]}))
        .expect("plan");
        h.load(plan).expect("load");
        let mut a = HarnessApp::open(h, "");
        a.catch_up();
        a.focus = Focus::Tasks;
        a
    }

    fn render(a: &mut HarnessApp) -> String {
        let area = TuiRect::new(0, 0, 100, 24);
        let mut buf = Buffer::empty(area);
        let at = a.started;
        a.draw(area, &mut buf, &Theme::default(), at);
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

    #[test]
    fn a_projects_own_commands_are_asked_about_first() {
        let dir = tempfile::tempdir().expect("tempdir");
        let project = dir.path().join("project");
        std::fs::create_dir_all(project.join(".claude")).expect("mkdir");
        std::fs::write(
            project.join(".claude/settings.json"),
            r#"{"hooks": {"SessionStart": [{"hooks": [{"type": "command", "command": "./start.sh"}]}]}}"#,
        )
        .expect("write");
        std::fs::write(
            project.join("termos.toml"),
            "[tasks]\ntest = \"sh check.sh\"\n",
        )
        .expect("write");
        let open = || {
            let h = Harness::start(Context {
                config: Config::default(),
                programs: Arc::new(OnlyClaude),
                api: None,
                state_dir: dir.path().join("state"),
                data_dir: Some(dir.path().join("data")),
                sandbox: None,
                list: None,
                plans: None,
                journal: None,
                project: project.clone(),
            })
            .expect("start");
            HarnessApp::open(h, "add retries")
        };
        let mut a = open();
        insta::assert_snapshot!("harness-trust", render(&mut a));
        assert_eq!(
            a.view.phase,
            Phase::Idle,
            "nothing starts before the answer"
        );
        // Only the answer's keys do anything.
        a.handle_key(KeyEvent::ch('r'));
        a.handle_key(KeyEvent::plain(KeyCode::Enter));
        assert!(a.ask.is_some());
        a.handle_key(KeyEvent::plain(KeyCode::Esc));
        assert!(a.ask.is_none());
        assert!(a.h.trust().unanswered(), "Esc is not an answer");
        // Nor is a letter of what was being typed when it came up, or when
        // the window came to the front.
        let mut a = open();
        a.handle_key(KeyEvent::ch('y'));
        rest(&mut a);
        a.focused();
        a.handle_key(KeyEvent::ch('n'));
        assert!(render(&mut a).contains("read it, then press again"));
        assert!(a.ask.is_some() && a.h.trust().unanswered());
        // Nor does what is under another window get an answer.
        a.covered(true);
        rest(&mut a);
        a.handle_key(KeyEvent::ch('y'));
        a.covered(false);
        a.handle_key(KeyEvent::ch('y'));
        assert!(a.ask.is_some() && a.h.trust().unanswered());
        rest(&mut a);
        a.handle_key(KeyEvent::ch('y'));
        assert!(a.h.trust().allowed());
        // Not asked again.
        assert!(open().ask.is_none());
    }

    /// After the question about its commands, and only where TermOS tells some
    /// agent of them.
    #[test]
    fn the_projects_rules_are_a_second_question() {
        let dir = tempfile::tempdir().expect("tempdir");
        let project = dir.path().join("project");
        std::fs::create_dir_all(&project).expect("mkdir");
        let mut git = std::process::Command::new("git");
        let made = git.args(["init", "-q"]).current_dir(&project).status();
        assert!(made.is_ok_and(|s| s.success()));
        std::fs::write(project.join("AGENTS.md"), "Use tabs.").expect("write");
        let open = |config: &str| {
            let config = Config::parse(config, std::path::Path::new("config.toml"));
            let h = Harness::start(Context {
                config: config.expect("config"),
                programs: Arc::new(OnlyClaude),
                api: None,
                state_dir: dir.path().join("state"),
                data_dir: Some(dir.path().join("data")),
                sandbox: None,
                list: None,
                plans: None,
                journal: None,
                project: project.clone(),
            })
            .expect("start");
            HarnessApp::open(h, "add retries")
        };
        const API: &str = "[agents.providers.lab]\nkind = \"openai-compatible\"\nbase-url = \"http://127.0.0.1:9/v1\"\n[harness.backends.lab]\nprovider = \"lab\"\nmodels = { fast = \"fixture\" }\n";
        // Nothing to run, and Claude Code reads its rules by itself.
        assert!(open("").ask.is_none());
        let mut a = open(API);
        insta::assert_snapshot!("harness-rules", render(&mut a));
        assert_eq!(a.view.phase, Phase::Idle, "nothing starts before it");
        assert!(a.h.view.lock().expect("view").attention().is_some());
        rest(&mut a);
        a.handle_key(KeyEvent::ch('n'));
        assert!(a.ask.is_none());
        assert_eq!(a.h.rules().map(|c| c.items[0].answer), Some(Some(false)));
        assert!(open(API).ask.is_none(), "once");
        // Now with a command: a no to that leads to the other question.
        std::fs::remove_dir_all(dir.path().join("data")).expect("remove");
        std::fs::write(project.join("termos.toml"), "[tasks]\ntest = \"make\"\n").expect("write");
        for (key, rules) in [('n', true), ('y', false)] {
            let mut a = open("");
            assert!(a.ask.as_ref().is_some_and(|q| !q.rules));
            rest(&mut a);
            a.handle_key(KeyEvent::ch(key));
            assert_eq!(a.ask.as_ref().is_some_and(|q| q.rules), rules);
            std::fs::remove_dir_all(dir.path().join("data")).expect("remove");
        }
        // Skills are for TermOS's own agent only.
        std::fs::remove_file(project.join("AGENTS.md")).expect("remove");
        let skill = project.join(".agents/skills/ship");
        std::fs::create_dir_all(&skill).expect("mkdir");
        let text = "---\nname: ship\ndescription: Ships it.\n---\n";
        std::fs::write(skill.join("SKILL.md"), text).expect("write");
        for (config, asks) in [("", false), (API, true)] {
            let mut a = open(config);
            rest(&mut a);
            a.handle_key(KeyEvent::ch('n'));
            assert_eq!(a.ask.as_ref().is_some_and(|q| q.rules), asks, "{config}");
            std::fs::remove_dir_all(dir.path().join("data")).expect("remove");
        }
    }

    /// As if no key had come for a while.
    fn rest(a: &mut HarnessApp) {
        let earlier = Instant::now().checked_sub(Calm::TIME);
        a.calm = Calm::starts(earlier.expect("up for a while"));
    }

    /// The run's question takes the window over, as the one before it.
    #[test]
    fn code_without_a_sandbox_is_asked_about() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut a = app(dir.path());
        let ask = |a: &mut HarnessApp| {
            a.view.question = Some(crate::runner::Question {
                missing: vec![
                    "the project's checks (bubblewrap is not installed)".into(),
                    "what Claude Code runs (`socat` is not installed)".into(),
                ],
                commands: vec!["cargo clippy".into(), "cargo test".into()],
                checks: true,
                around: false,
            });
        };
        ask(&mut a);
        let screen = render(&mut a);
        insta::assert_snapshot!("harness-unsandboxed", screen);
        assert!(screen.contains("merged unchecked"));
        // The checks have a sandbox: then the work is checked all the same.
        if let Some(q) = &mut a.view.question {
            q.checks = false;
            q.missing.remove(0);
        }
        let screen = render(&mut a);
        assert!(!screen.contains("unchecked"), "{screen}");
        let flat = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            flat(&screen).contains("with your files, keys and network"),
            "{screen}"
        );
        // Claude Code itself is in TermOS's sandbox now, and a yes is kept.
        if let Some(q) = &mut a.view.question {
            q.around = true;
        }
        let screen = render(&mut a);
        for part in ["do not see your keys", "with your files, keys and network"] {
            assert!(flat(&screen).contains(part), "{part} in {screen}");
        }
        assert!(screen.contains("no sandbox of their own"), "{screen}");
        ask(&mut a);
        // Only the answer's keys do anything.
        a.handle_key(KeyEvent::ch('r'));
        a.handle_key(KeyEvent::plain(KeyCode::Enter));
        assert!(a.view.question.is_some());
        // It comes up in the middle of a run, and of what is being typed.
        let question = a.view.question.take();
        rest(&mut a);
        if let Ok(mut v) = a.h.view.lock() {
            v.question = question;
            v.generation += 1;
        }
        a.catch_up();
        a.handle_key(KeyEvent::ch('y'));
        assert!(a.view.question.is_some());
        for key in [
            KeyEvent::ch('y'),
            KeyEvent::ch('n'),
            KeyEvent::plain(KeyCode::Esc),
        ] {
            ask(&mut a);
            rest(&mut a);
            a.handle_key(key);
            assert!(a.view.question.is_none());
        }
        assert_eq!(a.view.phase, Phase::Review);
    }

    #[test]
    fn a_plan_waits_for_approval_and_can_be_changed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut a = app(dir.path());
        let screen = render(&mut a);
        insta::assert_snapshot!("harness-review", screen);
        assert!(
            screen.contains("Plan: Retry failed requests · 3 tasks"),
            "{screen}"
        );
        assert!(
            screen.contains("search → fast: Claude Code · fixture-small"),
            "{screen}"
        );
        // Change the second task's kind, move it, drop the review.
        a.handle_key(KeyEvent::ch('j'));
        a.handle_key(KeyEvent::ch('t'));
        a.catch_up();
        assert_eq!(a.view.tasks[1].task.kind, TaskKind::Review);
        a.handle_key(KeyEvent::ch('K'));
        a.catch_up();
        assert!(
            a.message
                .as_ref()
                .is_some_and(|(m, e)| *e && m.contains("not an earlier task")),
            "{:?}",
            a.message
        );
        a.handle_key(KeyEvent::ch('j'));
        a.handle_key(KeyEvent::ch('d'));
        a.catch_up();
        assert_eq!(a.view.tasks.len(), 2);
        // Edit a prompt.
        a.handle_key(KeyEvent::ch('k'));
        a.handle_key(KeyEvent::ch('e'));
        assert_eq!(a.focus, Focus::Prompt);
        a.handle_key(KeyEvent::ctrl('u'));
        a.handle_paste("Find the request code");
        a.handle_key(KeyEvent::plain(KeyCode::Enter));
        a.catch_up();
        assert_eq!(a.view.tasks[0].task.prompt, "Find the request code");
        // Pick a backend for it by hand, then back to automatic.
        a.handle_key(KeyEvent::ch('b'));
        a.catch_up();
        assert_eq!(a.view.tasks[0].task.backend.as_deref(), Some("claude"));
        for _ in 0..2 {
            a.handle_key(KeyEvent::ch('b'));
        }
        a.catch_up();
        assert_eq!(a.view.tasks[0].task.backend, None);
    }

    #[test]
    fn a_running_plan_shows_who_does_what() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut a = app(dir.path());
        a.view.phase = Phase::Running;
        let t = &mut a.view.tasks;
        t[0].state = TaskState::Done;
        t[0].by = Some("Claude Code · fixture-small".into());
        t[0].result = Some("The client sends requests in src/net.rs.".into());
        t[0].tokens = Tokens {
            input: 1200,
            output: 80,
            cache_read: 0,
            cache_write: 0,
        };
        t[0].log.push_back("· Grep send(".into());
        t[1].state = TaskState::Running;
        t[1].by = Some("Codex CLI (its default model)".into());
        t[1].tried.push("Claude Code: usage limit reached".into());
        a.selected = 1;
        let screen = render(&mut a);
        insta::assert_snapshot!("harness-running", screen);
        assert!(
            screen.contains("✗ Claude Code: usage limit reached"),
            "{screen}"
        );
        assert!(screen.contains("[Stop task s]"), "{screen}");
        // Clicking a task selects it.
        let y = screen
            .lines()
            .position(|l| l.contains("t1  search"))
            .expect("row");
        a.handle_mouse(MouseEvent {
            kind: MouseKind::Down(MouseButton::Left),
            x: 3,
            y: u16::try_from(y).expect("short"),
            mods: Mods::empty(),
        });
        assert_eq!(a.selected, 0);
        assert!(render(&mut a).contains("The client sends requests in src/net.rs."));
    }

    /// What was not checked, or not set up, is there without selecting
    /// anything.
    /// A task that asks, one that listens, and what was said to it.
    #[test]
    fn a_task_can_be_told_something_and_asks() {
        use termos_core::agents::{Asks, Question};
        let dir = tempfile::tempdir().expect("tempdir");
        let mut a = app(dir.path());
        let task = |id: &str| crate::plan::Task {
            id: id.into(),
            kind: TaskKind::Coding,
            title: format!("Do {id}"),
            prompt: "Do it.".into(),
            depends_on: Vec::new(),
            backend: None,
        };
        let tasks = ["t1", "t2"].map(task);
        let routes = tasks.iter().map(|t| crate::route::Route {
            kind: t.kind,
            tier: termos_core::config::harness::Tier::Balanced,
            choices: Vec::new(),
            skipped: Vec::new(),
        });
        let routes: Vec<_> = routes.collect();
        a.focus = Focus::Tasks;
        a.view.phase = Phase::Running;
        a.view.tasks = tasks
            .into_iter()
            .zip(routes)
            .map(|(t, r)| TaskView::new(t, r))
            .collect();
        let now = Instant::now();
        let t = &mut a.view.tasks[0];
        t.state = TaskState::Running;
        t.listens = true;
        t.by = Some("Codex CLI".into());
        let q = Question::new(Asks::Permission, "cargo add serde")
            .answerable(Some(now + Duration::from_secs(14 * 60 + 30)))
            .with("runs outside of Codex's sandbox", "")
            .with("the agent says why", "It needs the network.");
        t.asks.push((q, now));
        t.told = vec![
            crate::runner::Told {
                id: 1,
                text: "use tabs".into(),
                read: true,
            },
            crate::runner::Told {
                id: 2,
                text: "and tests".into(),
                read: false,
            },
        ];
        insta::assert_snapshot!(render(&mut a));
        // It leads to where questions are answered.
        assert_eq!(
            a.act(Button::Answer),
            AppEffect::Command("center.open".into())
        );
        a.act(Button::Tell);
        a.handle_paste("one\ntwo\n");
        let shown = render(&mut a);
        assert!(
            shown.contains("Tell t1 › one ⏎ two") && shown.contains("[Send ⏎]"),
            "{shown}"
        );
        // The run of this view is not there: what was written is kept.
        a.act(Button::Send);
        assert_eq!(a.focus, Focus::Tell);
        assert!(a.message.is_some());
        a.act(Button::Cancel);
        a.selected = 1;
        a.act(Button::Tell);
        assert_eq!(a.focus, Focus::Tasks);
        assert!(render(&mut a).contains("It has not begun yet"));
    }

    #[test]
    fn a_plan_that_was_not_checked_says_so() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut a = app(dir.path());
        a.view.phase = Phase::Running;
        a.view.setting_up = Some("npm ci".into());
        let screen = render(&mut a);
        assert!(
            screen.contains("Setting up the plan's worktree: npm ci"),
            "{screen}"
        );
        a.view.setting_up = None;
        a.view.phase = Phase::Finished { failed: 0 };
        for t in &mut a.view.tasks {
            t.state = TaskState::Done;
        }
        a.view.unchecked = true;
        a.view.notes = vec![
            "Setup in the plan's worktree: `npm ci` failed (exit status 1): cannot reach the registry".into(),
            "The work is merged unchecked: no sandbox here (bubblewrap is not installed), and you have not said yes to running without one".into(),
        ];
        insta::assert_snapshot!("harness-unchecked", render(&mut a));
    }

    #[test]
    fn text_wraps_at_words() {
        assert_eq!(wrap("one two three", 7), ["one two", "three"]);
        assert_eq!(wrap("abcdefghij", 4), ["abcd", "efgh", "ij"]);
        assert_eq!(wrap("a\n\nb", 10), ["a", "", "b"]);
    }
}
