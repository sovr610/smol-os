// SPDX-License-Identifier: GPL-3.0-or-later
//! The window with all plans (`plans.open`, D-179): what runs, what waits and
//! for what, what was cut off, and what is done.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ratatui_core::buffer::Buffer;
use ratatui_core::layout::Rect as TuiRect;
use termos_core::app::{App, AppEffect, AppWaker, tui_style};
use termos_core::input::{KeyCode, KeyEvent, MouseButton, MouseEvent, MouseKind};
use termos_render::cell::{Attrs, Style};
use termos_render::icons::Icon;
use termos_render::theme::Theme;
use unicode_width::UnicodeWidthStr as _;

use crate::app::fit;
use crate::kept::{Kept, Stand, Start};
use crate::queue::{Plans, Watch};
use crate::runner::TaskState;
use crate::when;

/// Something clickable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Button {
    Plan(usize),
    Open,
    GoOn,
    Hold,
    Up,
    Down,
    Drop,
    Review,
    New,
}

/// How a plan stands, for its colour and for what can be done with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mark {
    Works,
    Waits,
    Asks,
    Done,
    Failed,
}

/// A plan as the list shows it.
#[derive(Clone)]
struct Item {
    kept: Kept,
    /// It runs or is paused in this TermOS.
    here: bool,
    /// Somebody works on it.
    held: bool,
}

impl Item {
    fn mark(&self) -> Mark {
        match &self.kept.stand {
            Stand::Running if self.held => Mark::Works,
            Stand::Running | Stand::Asks { .. } => Mark::Asks,
            Stand::Queued | Stand::Waits { .. } if self.kept.held.is_some() => Mark::Asks,
            Stand::Queued | Stand::Waits { .. } => Mark::Waits,
            Stand::Finished { failed: 0 } => Mark::Done,
            Stand::Finished { .. } => Mark::Failed,
        }
    }

    /// How it stands, in words. `goal`: of another plan, by its id.
    fn words(&self, goal: impl Fn(&str) -> Option<String>) -> String {
        let k = &self.kept;
        if let Some(why) = k.held.as_ref().filter(|_| !k.is_over()) {
            return format!("held: {why}");
        }
        match &k.stand {
            Stand::Running if self.held => "running".into(),
            Stand::Running => "cut off in the middle: g goes on".into(),
            Stand::Waits { until } => format!("waits for a limit until {}", when::at(*until)),
            Stand::Asks { why, until } => {
                let could = until.map(|t| format!(", which resets {}", when::at(t)));
                format!("stopped: {why}{}", could.unwrap_or_default())
            }
            Stand::Queued => match &k.start {
                Start::Turn => "waits for its turn".into(),
                Start::At(t) => format!("starts {}", when::at(*t)),
                Start::After(id) => format!(
                    "starts after \u{201c}{}\u{201d}, on top of its result",
                    goal(id).unwrap_or_else(|| id.clone())
                ),
            },
            Stand::Finished { failed: 0 } => format!("done {}", when::at(k.changed)),
            Stand::Finished { failed } => {
                format!("ended {}: {failed} did not finish", when::at(k.changed))
            }
        }
    }
}

fn read(plans: &Plans) -> Vec<Item> {
    let mut all: Vec<Item> = plans
        .store()
        .all()
        .into_iter()
        .map(|kept| Item {
            here: plans.get(&kept.id).is_some(),
            held: plans.store().is_held(&kept.id),
            kept,
        })
        .collect();
    // At work, then what waits in its order, then what is over, the last first.
    all.sort_by_key(|i| {
        let over = i.kept.is_over();
        let group = match i.kept.stand {
            Stand::Queued => 1,
            Stand::Finished { .. } => 2,
            _ => 0,
        };
        let at = if over { -i.kept.changed } else { i.kept.order };
        (group, at, i.kept.created)
    });
    all
}

/// What a thread has read, and whether one is about to read.
type Inbox = Mutex<(Option<Vec<Item>>, bool)>;

/// A plan for a list in a terminal.
#[derive(Debug, Clone)]
pub struct Listed {
    pub id: String,
    pub goal: String,
    /// How it stands, in words.
    pub stands: String,
}

/// All plans, as the window shows them.
pub fn listed(plans: &Plans) -> Vec<Listed> {
    let all = read(plans);
    // By its id: that is what the commands take.
    all.iter()
        .map(|i| Listed {
            id: i.kept.id.clone(),
            goal: crate::events::one_line(&i.kept.goal, 100),
            stands: format!(
                "{} · {}/{} tasks · {}",
                i.kept.project.display(),
                i.kept.done(),
                i.kept.tasks.len(),
                i.words(|_| None)
            ),
        })
        .collect()
}

pub struct PlansApp {
    plans: Plans,
    items: Vec<Item>,
    /// What a thread has read, and whether it is at it.
    inbox: Arc<Inbox>,
    selected: usize,
    top: usize,
    page: usize,
    buttons: Vec<(TuiRect, Button)>,
    message: Option<(String, bool)>,
    /// `d` was pressed on this plan: once more drops it.
    drops: Option<String>,
    waker: Arc<Mutex<Option<AppWaker>>>,
    _watch: Watch,
    /// At once, for tests.
    inline: bool,
}

impl std::fmt::Debug for PlansApp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PlansApp")
    }
}

impl PlansApp {
    pub fn open(plans: Plans) -> Self {
        Self::with(plans, false)
    }

    fn with(plans: Plans, inline: bool) -> Self {
        let waker: Arc<Mutex<Option<AppWaker>>> = Arc::default();
        let inbox: Arc<Inbox> = Arc::default();
        let look = {
            let (p, w, i) = (plans.clone(), Arc::clone(&waker), Arc::clone(&inbox));
            move || look(&p, &i, &w)
        };
        let watch = plans.watch(look.clone());
        let mut app = Self {
            items: Vec::new(),
            inbox,
            selected: 0,
            top: 0,
            page: 5,
            buttons: Vec::new(),
            message: None,
            drops: None,
            waker,
            _watch: watch,
            inline,
            plans,
        };
        if inline {
            app.items = read(&app.plans);
        } else {
            look();
        }
        app
    }

    fn refresh(&mut self) {
        if self.inline {
            self.take(read(&self.plans));
        } else {
            look(&self.plans, &self.inbox, &self.waker);
        }
    }

    /// The same plan stays selected when others come and go.
    fn take(&mut self, items: Vec<Item>) {
        let id = self.item().map(|i| i.kept.id.clone());
        self.items = items;
        let at = id.and_then(|id| self.items.iter().position(|i| i.kept.id == id));
        self.selected = at.unwrap_or(self.selected);
        self.selected = self.selected.min(self.items.len().saturating_sub(1));
    }

    fn item(&self) -> Option<&Item> {
        self.items.get(self.selected)
    }

    fn say(&mut self, text: impl Into<String>, error: bool) {
        self.message = Some((text.into(), error));
    }

    fn act(&mut self, b: Button) -> AppEffect {
        self.message = None;
        let dropping = self.drops.take();
        if let Button::Plan(n) = b {
            self.selected = n;
            return AppEffect::Redraw;
        }
        if b == Button::New {
            return AppEffect::Command("harness.open".into());
        }
        let Some(i) = self.item().cloned() else {
            return AppEffect::None;
        };
        let id = i.kept.id.clone();
        match b {
            Button::Open if i.here => {
                if let Some(place) = self.plans.get(&id).and_then(|h| h.place()) {
                    return AppEffect::GoTo(place);
                }
                return AppEffect::Command(format!("plans.show {id}"));
            }
            Button::Open if i.kept.is_over() => return self.act(Button::Review),
            Button::Open => self.say("It opens when it runs (g starts it now)", false),
            Button::GoOn if i.kept.is_over() => self.say("It is over", false),
            Button::GoOn => match self.plans.take(&id, true) {
                Ok(h) => {
                    return match h.place() {
                        Some(place) => AppEffect::GoTo(place),
                        None => AppEffect::Command(format!("plans.show {id}")),
                    };
                }
                Err(why) => self.say(why, true),
            },
            Button::Hold if i.kept.stand == Stand::Queued => {
                let changed = self.plans.store().change(&id, |k| {
                    k.held = match k.held {
                        Some(_) => None,
                        None => Some("you hold it back".into()),
                    };
                });
                self.changed(changed);
            }
            Button::Hold => self.say("Only what waits in the queue can be held back", false),
            Button::Up | Button::Down => self.shift(b == Button::Up),
            Button::Drop if i.here => {
                self.say("It is at work: open it and stop it (S) first", true);
            }
            Button::Drop if dropping.as_ref() != Some(&id) => {
                let what = match i.kept.stand {
                    Stand::Finished { .. } => "forgets it; its result stays",
                    Stand::Queued => "drops it",
                    _ => "drops it; what its tasks have done stays in their worktrees",
                };
                self.say(format!("d once more {what}"), false);
                self.drops = Some(id);
            }
            Button::Drop => {
                match self.plans.store().remove(&id) {
                    Ok(true) => self.say("Dropped", false),
                    Ok(false) => self.say("Another TermOS works on it", true),
                    Err(e) => self.say(e.to_string(), true),
                }
                self.plans.poke();
            }
            Button::Review => match &i.kept.worktree {
                Some(name) => return AppEffect::Command(format!("worktree.review {name}")),
                None => self.say("It has no worktree: it worked in the project itself", false),
            },
            Button::Plan(_) | Button::New => {}
        }
        AppEffect::Redraw
    }

    fn changed(&mut self, done: std::io::Result<Option<Kept>>) {
        match done {
            Ok(Some(_)) => self.plans.poke(),
            Ok(None) => self.say("It has just begun, or another TermOS works on it", true),
            Err(e) => self.say(e.to_string(), true),
        }
    }

    /// Moves the selected plan by one place in the queue.
    fn shift(&mut self, up: bool) {
        let queued = |i: &Item| i.kept.stand == Stand::Queued;
        let at = self.selected;
        let other = if up { at.checked_sub(1) } else { Some(at + 1) };
        let pair = other.and_then(|o| Some((self.items.get(at)?, self.items.get(o)?)));
        let Some((a, b)) = pair.filter(|(a, b)| queued(a) && queued(b)) else {
            self.say("Only what waits in the queue has an order", false);
            return;
        };
        let (a, b) = (a.kept.clone(), b.kept.clone());
        // Those made at the same time can have the same number.
        let (to_a, to_b) = match (a.order == b.order, up) {
            (false, _) => (b.order, a.order),
            (true, true) => (a.order - 1, b.order),
            (true, false) => (a.order + 1, b.order),
        };
        let store = self.plans.store();
        let first = store.change(&a.id, |k| k.order = to_a);
        let done = match first {
            Ok(Some(_)) => store.change(&b.id, |k| k.order = to_b),
            other => other,
        };
        self.changed(done);
    }

    fn draw(&mut self, area: TuiRect, buf: &mut Buffer, theme: &Theme) {
        self.buttons.clear();
        let c = &theme.colors;
        let st = |fg| tui_style(Style::new().fg(fg));
        for y in area.top()..area.bottom() {
            buf.set_string(
                area.x,
                y,
                " ".repeat(usize::from(area.width)),
                tui_style(Style::new()),
            );
        }
        if area.width < 20 || area.height < 5 {
            return;
        }
        let w = area.width.saturating_sub(2);
        let count = |m: Mark| self.items.iter().filter(|i| i.mark() == m).count();
        let (works, waits, asks) = (count(Mark::Works), count(Mark::Waits), count(Mark::Asks));
        let head = format!("{works} running · {waits} waiting · {asks} need you");
        buf.set_string(area.x + 1, area.y, fit(&head, w), st(c.muted));
        let body = TuiRect::new(
            area.x,
            area.y + 1,
            area.width,
            area.height.saturating_sub(2),
        );
        if self.items.is_empty() {
            let text = "No plans yet. `n` plans a goal; there, `w` keeps the plan for later.";
            buf.set_string(body.x + 1, body.y + 1, fit(text, w), st(c.muted));
        }
        // Two lines for each, and one between.
        self.page = usize::from(body.height / 3).max(1);
        if self.selected < self.top {
            self.top = self.selected;
        } else if self.selected >= self.top + self.page {
            self.top = self.selected + 1 - self.page;
        }
        let goals = |id: &str| {
            let one = self.items.iter().find(|i| i.kept.id == id)?;
            Some(fit(&one.kept.goal, 30))
        };
        let shown = self.items.iter().enumerate().skip(self.top).take(self.page);
        for (row, (n, i)) in shown.enumerate() {
            let y = body.y + row as u16 * 3;
            if y + 1 >= body.bottom() {
                break;
            }
            let (sign, colour) = match i.mark() {
                Mark::Works => ("◐", c.accent),
                Mark::Waits => ("◷", c.muted),
                Mark::Asks => ("‖", c.warn),
                Mark::Done => ("✓", c.accent),
                Mark::Failed => ("!", c.warn),
            };
            let chosen = n == self.selected;
            let goal = i.kept.goal.lines().next().unwrap_or_default();
            let style = Style::new().fg(if chosen { c.accent } else { c.fg });
            let style = if chosen {
                style.attrs(Attrs::BOLD)
            } else {
                style
            };
            buf.set_string(body.x, y, if chosen { "›" } else { " " }, st(c.accent));
            buf.set_string(body.x + 1, y, sign, st(colour));
            buf.set_string(
                body.x + 3,
                y,
                fit(goal, w.saturating_sub(3)),
                tui_style(style),
            );
            let project = i.kept.project.file_name().map(|n| n.to_string_lossy());
            let k = &i.kept;
            let failed = k
                .tasks
                .iter()
                .filter(|t| matches!(t.state, TaskState::Failed(_)))
                .count();
            let failed = match failed {
                0 => String::new(),
                n => format!(", {n} failed"),
            };
            let by = k.asked_by.as_ref().map(|b| format!(" · for {b}"));
            let line = format!(
                "{} · {}/{} tasks{failed}{} · {}",
                project.unwrap_or_default(),
                k.done(),
                k.tasks.len(),
                by.unwrap_or_default(),
                i.words(goals)
            );
            let line = fit(&line, w.saturating_sub(3));
            buf.set_string(body.x + 3, y + 1, line, st(c.muted));
            self.buttons
                .push((TuiRect::new(body.x, y, body.width, 2), Button::Plan(n)));
        }
        self.draw_footer(buf, area, theme);
    }

    fn draw_footer(&mut self, buf: &mut Buffer, area: TuiRect, theme: &Theme) {
        let (y, c) = (area.bottom() - 1, &theme.colors);
        let w = area.width.saturating_sub(2);
        if let Some((m, error)) = &self.message {
            let colour = if *error { c.error } else { c.fg };
            let style = tui_style(Style::new().fg(colour));
            buf.set_string(area.x + 1, y, fit(m, w), style);
            return;
        }
        let i = self.item();
        let buttons: &[(&str, Button)] = match i.map(|i| (&i.kept.stand, i.mark())) {
            None => &[("New n", Button::New)],
            Some((Stand::Queued, _)) => {
                let held = i.is_some_and(|i| i.kept.held.is_some());
                &[
                    ("Start now g", Button::GoOn),
                    (if held { "Release h" } else { "Hold h" }, Button::Hold),
                    ("↑ K", Button::Up),
                    ("↓ J", Button::Down),
                    ("Drop d", Button::Drop),
                    ("New n", Button::New),
                ]
            }
            Some((Stand::Finished { .. }, _)) => &[
                ("Review the result R", Button::Review),
                ("Forget d", Button::Drop),
                ("New n", Button::New),
            ],
            Some((_, Mark::Works)) => &[("Open ⏎", Button::Open), ("New n", Button::New)],
            Some(_) => &[
                ("Go on now g", Button::GoOn),
                ("Open ⏎", Button::Open),
                ("Drop d", Button::Drop),
                ("New n", Button::New),
            ],
        };
        let mut x = area.x + 1;
        for (label, b) in buttons {
            let text = format!("[{label}]");
            let wide = text.width() as u16;
            if x + wide >= area.right() {
                break;
            }
            buf.set_string(x, y, &text, tui_style(theme.overlay_key));
            self.buttons.push((TuiRect::new(x, y, wide, 1), *b));
            x += wide + 1;
        }
    }
}

/// Reads the files on a thread of its own; one at a time, and once more when
/// something changed meanwhile.
fn look(plans: &Plans, inbox: &Arc<Inbox>, waker: &Arc<Mutex<Option<AppWaker>>>) {
    if let Ok(mut i) = inbox.lock()
        && std::mem::replace(&mut i.1, true)
    {
        return;
    }
    let (plans, inbox, waker) = (plans.clone(), Arc::clone(inbox), Arc::clone(waker));
    std::thread::spawn(move || {
        // What comes now, comes together.
        std::thread::sleep(Duration::from_millis(30));
        if let Ok(mut i) = inbox.lock() {
            i.1 = false;
        }
        let all = read(&plans);
        if let Ok(mut i) = inbox.lock() {
            i.0 = Some(all);
        }
        if let Some(w) = waker.lock().ok().and_then(|w| w.clone()) {
            w.wake();
        }
    });
}

impl App for PlansApp {
    fn title(&self) -> String {
        "Plans".into()
    }

    fn icon(&self) -> Icon {
        Icon::Agent
    }

    fn set_waker(&mut self, waker: AppWaker) {
        if let Ok(mut w) = self.waker.lock() {
            *w = Some(waker);
        }
        // What was read before there was one.
        self.refresh();
    }

    fn catch_up(&mut self) {
        let new = self.inbox.lock().ok().and_then(|mut i| i.0.take());
        if let Some(items) = new {
            self.take(items);
        }
    }

    fn deadline(&self) -> Option<Instant> {
        None
    }

    fn reopen(&self) -> Option<String> {
        Some("plans.open".into())
    }

    fn handle_key(&mut self, k: KeyEvent) -> AppEffect {
        let last = self.items.len().saturating_sub(1);
        let to = match k.code {
            KeyCode::Up | KeyCode::Char('k') => self.selected.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => self.selected + 1,
            KeyCode::PageUp => self.selected.saturating_sub(self.page),
            KeyCode::PageDown => self.selected + self.page,
            KeyCode::Home => 0,
            KeyCode::End => last,
            KeyCode::Char('q') | KeyCode::Esc => return AppEffect::Close,
            KeyCode::Enter => return self.act(Button::Open),
            KeyCode::Char('g') => return self.act(Button::GoOn),
            KeyCode::Char('h') => return self.act(Button::Hold),
            KeyCode::Char('K') => return self.act(Button::Up),
            KeyCode::Char('J') => return self.act(Button::Down),
            KeyCode::Char('d') => return self.act(Button::Drop),
            KeyCode::Char('R') => return self.act(Button::Review),
            KeyCode::Char('n') => return self.act(Button::New),
            _ => return AppEffect::None,
        };
        self.selected = to.min(last);
        self.drops = None;
        self.message = None;
        AppEffect::Redraw
    }

    fn handle_mouse(&mut self, ev: MouseEvent) -> AppEffect {
        match ev.kind {
            MouseKind::Down(MouseButton::Left) => {
                let hit = |r: &TuiRect| {
                    ev.x >= r.x && ev.x < r.right() && ev.y >= r.y && ev.y < r.bottom()
                };
                let b = self.buttons.iter().rev().find(|(r, _)| hit(r));
                match b.map(|(_, b)| *b) {
                    Some(b) => self.act(b),
                    None => AppEffect::None,
                }
            }
            MouseKind::ScrollUp => {
                self.selected = self.selected.saturating_sub(1);
                AppEffect::Redraw
            }
            MouseKind::ScrollDown => {
                let last = self.items.len().saturating_sub(1);
                self.selected = (self.selected + 1).min(last);
                AppEffect::Redraw
            }
            _ => AppEffect::None,
        }
    }

    fn render(&mut self, area: TuiRect, buf: &mut Buffer, theme: &Theme) {
        self.draw(area, buf, theme);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kept::tests::kept;

    fn screen(a: &mut PlansApp) -> String {
        let area = TuiRect::new(0, 0, 90, 24);
        let mut buf = Buffer::empty(area);
        a.draw(area, &mut buf, &Theme::default());
        let line = |y| {
            let cells = (0..area.width).map(|x| buf.cell((x, y)).map_or(" ", |c| c.symbol()));
            cells.collect::<String>().trim_end().to_owned() + "\n"
        };
        (0..area.height).map(line).collect()
    }

    fn key(a: &mut PlansApp, c: char) -> AppEffect {
        let e = a.handle_key(KeyEvent::new(
            KeyCode::Char(c),
            termos_core::input::Mods::empty(),
        ));
        a.refresh();
        e
    }

    fn some(plans: &Plans) {
        let plan = |id: &str, goal: &str, order, stand| Kept {
            goal: goal.into(),
            order,
            stand,
            project: if cfg!(windows) {
                "C:\\shop"
            } else {
                "/home/me/shop"
            }
            .into(),
            ..kept(id)
        };
        let far = 32_503_680_000;
        let all = [
            plan("a", "add retries to the client", 1, Stand::Running),
            plan(
                "b",
                "translate the texts",
                2,
                Stand::Asks {
                    why: "Codex CLI reached its plan's limit".into(),
                    until: None,
                },
            ),
            plan("c", "write the documents", 3, Stand::Queued),
            Kept {
                start: Start::After("c".into()),
                ..plan("d", "then a release", 4, Stand::Queued)
            },
            Kept {
                held: Some("the plan x is gone".into()),
                start: Start::At(far),
                ..plan("e", "tidy up", 5, Stand::Queued)
            },
        ];
        for k in &all {
            plans.store().save(k).expect("save");
        }
    }

    #[test]
    fn every_plan_says_what_it_waits_for() {
        let dir = tempfile::tempdir().expect("tempdir");
        let plans = Plans::new(dir.path());
        let mut a = PlansApp::with(plans.clone(), true);
        assert!(screen(&mut a).contains("No plans yet"));
        some(&plans);
        a.refresh();
        insta::assert_snapshot!("plans", screen(&mut a));
        // The queue is the user's to order, and to hold.
        a.selected = 2;
        key(&mut a, 'J');
        let order =
            |a: &PlansApp| -> String { a.items.iter().map(|i| i.kept.id.as_str()).collect() };
        assert_eq!(order(&a), "abdce");
        assert_eq!(a.item().expect("one").kept.id, "c", "it stays selected");
        key(&mut a, 'h');
        assert!(plans.store().load("c").expect("c").held.is_some());
        key(&mut a, 'h');
        assert!(plans.store().load("c").expect("c").held.is_none());
        // Dropped only at the second key.
        key(&mut a, 'd');
        assert_eq!(a.items.len(), 5);
        a.handle_key(KeyEvent::new(
            KeyCode::Up,
            termos_core::input::Mods::empty(),
        ));
        key(&mut a, 'd');
        assert_eq!(a.items.len(), 5, "another plan");
        key(&mut a, 'd');
        assert_eq!(order(&a), "abce");
        // What somebody works on is left alone.
        let _held = plans.store().hold("a").expect("io").expect("free");
        a.refresh();
        a.selected = 0;
        key(&mut a, 'd');
        key(&mut a, 'd');
        assert_eq!(order(&a), "abce");
    }
}
