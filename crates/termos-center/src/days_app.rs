// SPDX-License-Identifier: GPL-3.0-or-later
//! The window for what the agents did each day (`agent.days`, D-139): a
//! list by day, each entry with its times, agent, title and folder, and
//! from there the review of that folder or its files.
//!
//! It reads the logs when it opens, on a thread of its own, and again only
//! when asked.

use std::sync::{Arc, Mutex};

use jiff::ToSpan as _;
use jiff::civil::Date;
use jiff::tz::TimeZone;
use ratatui_core::buffer::Buffer;
use ratatui_core::layout::Rect as TuiRect;
use termos_core::app::{App, AppEffect, AppWaker};
use termos_core::config::Config;
use termos_core::input::{KeyCode, KeyEvent, MouseButton, MouseEvent, MouseKind};
use termos_core::paths::Paths;
use termos_render::cell::{Attrs, Style};
use termos_render::icons::Icon;
use termos_render::theme::Theme;

use crate::app::{Ui, fit, width};
use crate::days::{Days, Item, Place, read};

/// What day it is, for the user.
type Today = Box<dyn Fn() -> Date + Send>;

/// Reads the days from the first to the last.
pub type ReadDays = Arc<dyn Fn(Date, Date) -> Days + Send + Sync>;

/// Days read at first, and more each time.
const FIRST: i32 = 7;

/// What a click does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Button {
    Item(usize),
    Review,
    Files,
    Automatic,
    More,
    Refresh,
}

pub struct DaysApp {
    read: ReadDays,
    /// For `read`: the settings as they are now.
    config: Arc<Mutex<Config>>,
    now: Today,
    /// The last day read, and how many.
    last: Date,
    count: i32,
    tz: TimeZone,
    found: Option<Days>,
    /// Also those nobody talked to.
    automatic: bool,
    selected: usize,
    /// The entry was clicked: a second click opens it.
    clicked: bool,
    top: usize,
    message: Option<String>,
    /// What was read, by which look: an earlier one may end later, and with
    /// other settings.
    inbox: Arc<Mutex<Option<(u32, Days)>>>,
    looks: u32,
    waker: Arc<Mutex<Option<AppWaker>>>,
    reading: bool,
    inline: bool,
    buttons: Vec<(TuiRect, Button)>,
    page: usize,
}

impl std::fmt::Debug for DaysApp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DaysApp").finish_non_exhaustive()
    }
}

/// A row of the list.
enum Row<'a> {
    Day(Date, usize),
    Item(usize, &'a Item),
}

impl DaysApp {
    /// Over the logs on this computer.
    pub fn open(paths: Paths, config: Config) -> Self {
        let tz = TimeZone::system();
        let zone = tz.clone();
        let config = Arc::new(Mutex::new(config));
        let settings = Arc::clone(&config);
        let read: ReadDays = Arc::new(move |first, last| {
            let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
                .filter(|h| !h.is_empty())
                .map(std::path::PathBuf::from);
            let config = settings
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let at = Place {
                paths: &paths,
                config: &config,
                get: &|k| std::env::var(k).ok(),
                home: home.as_deref(),
                tz: zone.clone(),
            };
            read(&at, first, last)
        });
        Self::with(
            read,
            config,
            Box::new(|| jiff::ZonedDateTime::now().date()),
            tz,
            false,
        )
    }

    /// Over `read`; `inline`: at once (tests).
    fn with(
        read: ReadDays,
        config: Arc<Mutex<Config>>,
        now: Today,
        tz: TimeZone,
        inline: bool,
    ) -> Self {
        let mut app = Self {
            read,
            config,
            last: now(),
            now,
            count: FIRST,
            tz,
            found: None,
            automatic: false,
            selected: 0,
            clicked: false,
            top: 0,
            message: None,
            inbox: Arc::new(Mutex::new(None)),
            looks: 0,
            waker: Arc::new(Mutex::new(None)),
            reading: false,
            inline,
            buttons: Vec::new(),
            page: 10,
        };
        app.look();
        app
    }

    fn look(&mut self) {
        let (read, count, last) = (Arc::clone(&self.read), self.count, self.last);
        let first = last.saturating_sub((count - 1).days());
        self.looks += 1;
        let mine = self.looks;
        if self.inline {
            let found = read(first, last);
            self.show(|a| a.found = Some(found));
            return;
        }
        self.reading = true;
        let (inbox, waker) = (Arc::clone(&self.inbox), Arc::clone(&self.waker));
        std::thread::spawn(move || {
            let found = read(first, last);
            if let Ok(mut slot) = inbox.lock()
                && slot.as_ref().is_none_or(|(n, _)| *n < mine)
            {
                *slot = Some((mine, found));
            }
            if let Some(w) = waker.lock().ok().and_then(|w| w.clone()) {
                w.wake();
            }
        });
    }

    /// The entries shown, in order.
    fn items(&self) -> Vec<&Item> {
        self.found
            .iter()
            .flat_map(|f| &f.days)
            .flat_map(|d| &d.items)
            .filter(|i| self.automatic || !i.automatic)
            .collect()
    }

    fn rows(&self) -> Vec<Row<'_>> {
        let mut rows = Vec::new();
        let mut n = 0;
        for d in self.found.iter().flat_map(|f| &f.days) {
            let shown: Vec<&Item> = d
                .items
                .iter()
                .filter(|i| self.automatic || !i.automatic)
                .collect();
            if shown.is_empty() {
                continue;
            }
            rows.push(Row::Day(d.date, shown.len()));
            for i in shown {
                rows.push(Row::Item(n, i));
                n += 1;
            }
        }
        rows
    }

    fn select(&mut self, to: usize) -> AppEffect {
        let n = self.items().len();
        self.selected = to.min(n.saturating_sub(1));
        self.clicked = false;
        AppEffect::Redraw
    }

    /// Changes what the list shows; the entry selected stays selected, also
    /// where others came in before it.
    fn show(&mut self, change: impl FnOnce(&mut Self)) {
        let entries = |a: &Self| -> Vec<(Date, Item)> {
            let mut date = None;
            a.rows()
                .into_iter()
                .filter_map(|r| match r {
                    Row::Day(d, _) => {
                        date = Some(d);
                        None
                    }
                    Row::Item(_, i) => Some((date?, i.clone())),
                })
                .collect()
        };
        let was = entries(self).into_iter().nth(self.selected);
        change(self);
        // Its times can have moved on.
        let same = |(d, i): &(Date, Item)| {
            was.as_ref().is_some_and(|(wd, w)| {
                (d, &i.who, &i.account, &i.folder, &i.title)
                    == (wd, &w.who, &w.account, &w.folder, &w.title)
            })
        };
        let to = entries(self).iter().position(same);
        self.select(to.unwrap_or(self.selected));
    }

    /// Runs `command` for the selected entry's folder.
    fn go(&mut self, command: &str) -> AppEffect {
        let Some(folder) = self.items().get(self.selected).map(|i| i.folder.clone()) else {
            return AppEffect::None;
        };
        self.message = Some(match folder {
            Some(f) if f.is_dir() => {
                return AppEffect::Command(format!("{command} {}", f.display()));
            }
            Some(f) => format!("{} is not there any more", f.display()),
            None => "its log does not say which folder it was in".into(),
        });
        AppEffect::Redraw
    }

    fn press(&mut self, button: Button) -> AppEffect {
        self.message = None;
        match button {
            Button::Item(i) if i == self.selected && self.clicked => {
                self.clicked = false;
                return self.go("review.open");
            }
            Button::Item(i) => {
                self.select(i);
                self.clicked = true;
            }
            Button::Review => return self.go("review.open"),
            Button::Files => return self.go("files.open"),
            Button::Automatic => self.show(|a| a.automatic = !a.automatic),
            Button::More if !self.reading => {
                self.count += FIRST;
                self.look();
            }
            Button::Refresh if !self.reading => {
                self.last = (self.now)();
                self.look();
            }
            Button::More | Button::Refresh => {}
        }
        AppEffect::Redraw
    }

    /// What the list leaves out.
    fn left_out(&self) -> String {
        let Some(f) = &self.found else {
            return "reading the logs…".into();
        };
        let mut parts = Vec::new();
        let hidden = f
            .days
            .iter()
            .flat_map(|d| &d.items)
            .filter(|i| i.automatic)
            .count();
        if hidden > 0 && !self.automatic {
            parts.push(format!("{hidden} automatic not shown (a)"));
        }
        if f.without_clis {
            parts.push("the CLIs' logs are not read ([center] cli-usage)".to_owned());
        }
        if f.skipped > 0 {
            parts.push(match f.skipped {
                1 => "one log could not be read".to_owned(),
                n => format!("{n} logs could not be read"),
            });
        }
        if self.reading {
            parts.push("reading…".to_owned());
        }
        parts.join(" · ")
    }

    fn clock(&self, t: i64) -> String {
        jiff::Timestamp::from_second(t).map_or_else(
            |_| String::new(),
            |t| {
                t.to_zoned_datetime(self.tz.clone())
                    .strftime("%H:%M")
                    .to_string()
            },
        )
    }
}

/// "today", "yesterday", else "Wednesday, 24 December".
pub fn day_name(date: Date, today: Date) -> String {
    if date == today {
        return "today".into();
    }
    if today.yesterday().is_ok_and(|y| y == date) {
        return "yesterday".into();
    }
    date.strftime("%A, %-d %B").to_string()
}

impl App for DaysApp {
    fn title(&self) -> String {
        "What the agents did".into()
    }

    fn icon(&self) -> Icon {
        Icon::Agent
    }

    fn reopen(&self) -> Option<String> {
        Some("agent.days".into())
    }

    fn busy(&self) -> bool {
        self.reading
    }

    fn set_waker(&mut self, waker: AppWaker) {
        if let Ok(mut slot) = self.waker.lock() {
            *slot = Some(waker.clone());
        }
        if self.inbox.lock().is_ok_and(|i| i.is_some()) {
            waker.wake();
        }
    }

    fn catch_up(&mut self) {
        let done = self.inbox.lock().ok().and_then(|mut i| i.take());
        if let Some((look, found)) = done
            && look == self.looks
        {
            self.reading = false;
            self.show(|a| a.found = Some(found));
        }
    }

    fn config_changed(&mut self, config: &Config) {
        let mut mine = self
            .config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let other = mine.center.cli_usage != config.center.cli_usage;
        *mine = config.clone();
        drop(mine);
        // What must not be read is not shown any longer either.
        if other {
            self.found = None;
            self.look();
        }
    }

    fn handle_key(&mut self, key: KeyEvent) -> AppEffect {
        use termos_core::input::Mods;
        if key.mods.intersects(Mods::CTRL | Mods::ALT) {
            return AppEffect::None;
        }
        let had = self.message.is_some();
        let effect = match key.code {
            KeyCode::Esc | KeyCode::Char('q') => AppEffect::Close,
            KeyCode::Down | KeyCode::Char('j') => {
                self.message = None;
                self.select(self.selected + 1)
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.message = None;
                self.select(self.selected.saturating_sub(1))
            }
            KeyCode::PageDown | KeyCode::Char(' ') => self.select(self.selected + self.page),
            KeyCode::PageUp => self.select(self.selected.saturating_sub(self.page)),
            KeyCode::Home => self.select(0),
            KeyCode::End => self.select(usize::MAX),
            KeyCode::Enter => self.press(Button::Review),
            KeyCode::Char('f') => self.press(Button::Files),
            KeyCode::Char('a') => self.press(Button::Automatic),
            KeyCode::Char('m') => self.press(Button::More),
            KeyCode::Char('r') => self.press(Button::Refresh),
            _ => AppEffect::None,
        };
        match effect {
            AppEffect::None if had => {
                self.message = None;
                AppEffect::Redraw
            }
            e => e,
        }
    }

    fn handle_mouse(&mut self, event: MouseEvent) -> AppEffect {
        match event.kind {
            MouseKind::Down(MouseButton::Left) => {
                let at = |r: &TuiRect| {
                    event.x >= r.x && event.x < r.right() && event.y >= r.y && event.y < r.bottom()
                };
                match self.buttons.iter().find(|(r, _)| at(r)).map(|(_, b)| *b) {
                    Some(b) => self.press(b),
                    None => AppEffect::None,
                }
            }
            MouseKind::ScrollDown => self.select(self.selected + 3),
            MouseKind::ScrollUp => self.select(self.selected.saturating_sub(3)),
            _ => AppEffect::None,
        }
    }

    fn render(&mut self, area: TuiRect, buf: &mut Buffer, theme: &Theme) {
        self.buttons.clear();
        if area.height < 7 || area.width < 30 {
            return;
        }
        let mut buttons = Vec::new();
        let mut ui = Ui {
            buf,
            theme,
            buttons: &mut buttons,
            area,
        };
        let muted = ui.muted();
        let mut x = area.x + 1;
        for (label, b) in [
            ("Review its folder", Button::Review),
            ("Files", Button::Files),
            (
                if self.automatic {
                    "Hide automatic"
                } else {
                    "Show automatic"
                },
                Button::Automatic,
            ),
            ("Earlier", Button::More),
            ("Refresh", Button::Refresh),
        ] {
            x = ui.button(x, area.y, label, b);
        }
        let top = area.y + 2;
        let height = area.height - 5;
        let today = (self.now)();
        self.page = usize::from(height.max(2) - 1);
        let rows = self.rows();
        let at = rows
            .iter()
            .position(|r| matches!(r, Row::Item(i, _) if *i == self.selected))
            .unwrap_or(0);
        // Its day's heading stays with the first entry of a day.
        let above = usize::from(at > 0 && matches!(rows.get(at - 1), Some(Row::Day(..))));
        let mut first = self.top.min(at - above);
        if at >= first + usize::from(height) {
            first = at + 1 - usize::from(height);
        }
        if rows.is_empty() && self.found.is_some() {
            ui.text(area.x + 1, top, "Nothing in these days", ui.muted());
        }
        for (y, row) in (top..top + height).zip(rows.iter().skip(first)) {
            match row {
                Row::Day(date, n) => {
                    let end = ui.heading(area.x + 1, y, &day_name(*date, today));
                    ui.text(end + 2, y, &n.to_string(), muted);
                }
                Row::Item(i, item) => {
                    let selected = *i == self.selected;
                    let base = Style::new().fg(theme.colors.fg);
                    let (text, quiet) = if selected {
                        let s = theme.colors.selected(base).attrs(Attrs::BOLD);
                        (
                            s,
                            theme.colors.selected(Style::new().fg(theme.colors.muted)),
                        )
                    } else {
                        (base, muted)
                    };
                    let line = TuiRect::new(area.x, y, area.width, 1);
                    if selected {
                        ui.text(area.x, y, &" ".repeat(usize::from(area.width)), text);
                    }
                    let when = format!("{}–{}", self.clock(item.from), self.clock(item.to));
                    let mut x = ui.text(area.x + 2, y, &when, quiet) + 2;
                    let who = match &item.account {
                        Some(a) => format!("{} ({a})", item.who),
                        None => item.who.clone(),
                    };
                    // The title is what the list is for: half of what is left
                    // is its own.
                    let who_room = (area.width / 5).clamp(9, 20);
                    ui.text(x, y, &fit(&who, who_room), quiet);
                    x += who_room + 2;
                    let left = area.right().saturating_sub(x + 1);
                    let folder = item
                        .folder
                        .as_deref()
                        .map(|f| short_folder(f, (left / 2).saturating_sub(2).min(30)))
                        .unwrap_or_default();
                    let gap = if folder.is_empty() { 0 } else { 2 };
                    let room = left.saturating_sub(width(&folder) + gap);
                    ui.text(x, y, &fit(titled(item), room), text);
                    let fx = area.right().saturating_sub(width(&folder) + 1);
                    ui.text(fx.max(x), y, &folder, quiet);
                    ui.buttons.push((line, Button::Item(*i)));
                }
            }
        }
        // All of the one selected.
        if let Some(i) = self.items().get(self.selected) {
            let folder = i.folder.as_deref().map(|f| {
                let f = termos_core::trust::visible(&f.display().to_string());
                format!("  {f}")
            });
            let all = format!("{}{}", titled(i), folder.unwrap_or_default());
            let line = fit(&all, area.width - 2);
            ui.text(area.x + 1, area.bottom() - 3, &line, muted);
        }
        let note = self.message.clone().unwrap_or_else(|| self.left_out());
        let style = if self.message.is_some() {
            Style::new().fg(theme.colors.accent)
        } else {
            muted
        };
        ui.text(area.x + 1, area.bottom() - 2, &note, style);
        ui.text(
            area.x + 1,
            area.bottom() - 1,
            "↑↓ move · Enter review its folder · f files · a automatic · m earlier · r refresh · q close",
            muted,
        );
        self.top = first;
        self.buttons = buttons;
    }
}

fn titled(item: &Item) -> &str {
    if item.title.is_empty() {
        "(no title)"
    } else {
        &item.title
    }
}

/// The end of a folder's path, at most `max` columns: whole parts of it, or
/// nothing where not even its name has room.
fn short_folder(folder: &std::path::Path, max: u16) -> String {
    let full = termos_core::trust::visible(&folder.display().to_string());
    if width(&full) <= max {
        return full;
    }
    let mut out = String::new();
    for (i, _) in full
        .char_indices()
        .rev()
        .filter(|(_, c)| "/\\".contains(*c))
    {
        let end = format!("…{}", &full[i..]);
        if width(&end) > max {
            break;
        }
        out = end;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::days::Day;

    fn item(who: &str, title: &str, folder: &str, from: i64, automatic: bool) -> Item {
        Item {
            who: who.into(),
            account: (who == "Codex").then(|| "work".into()),
            title: title.into(),
            folder: (!folder.is_empty()).then(|| folder.into()),
            from,
            to: from + 3600,
            automatic,
        }
    }

    fn app(folder: &str) -> DaysApp {
        let folder = folder.to_owned();
        let read: ReadDays = Arc::new(move |first, last| {
            let day = |date: Date, items| Day { date, items };
            let noon = |d: Date| {
                d.at(12, 0, 0, 0)
                    .to_zoned_datetime(TimeZone::UTC)
                    .expect("a time")
                    .timestamp()
                    .as_second()
            };
            let y = last.yesterday().expect("a day");
            let mut days = vec![
                day(
                    last,
                    vec![item(
                        "Claude Code",
                        "Fix the login",
                        &folder,
                        noon(last),
                        false,
                    )],
                ),
                day(
                    y,
                    vec![
                        item(
                            "Codex",
                            "",
                            "/home/someone/projects/a/very/deep/folder",
                            noon(y),
                            false,
                        ),
                        item("Harness", "Add retries", "", noon(y) - 7200, false),
                        item("Claude Code", "Write tests", &folder, noon(y) - 9000, true),
                    ],
                ),
            ];
            if (last - first).get_days() > 7 {
                let d = last.saturating_sub(9.days());
                days.push(day(
                    d,
                    vec![item("Gemini CLI", "Older", &folder, noon(d), false)],
                ));
            }
            Days {
                days,
                skipped: 1,
                without_clis: false,
            }
        });
        with(read)
    }

    fn with(read: ReadDays) -> DaysApp {
        let config = Arc::new(Mutex::new(Config::default()));
        let today = || "2026-12-25".parse().expect("a date");
        DaysApp::with(read, config, Box::new(today), TimeZone::UTC, true)
    }

    fn render(app: &mut DaysApp, w: u16, h: u16) -> String {
        let area = TuiRect::new(0, 0, w, h);
        let mut buf = Buffer::empty(area);
        app.render(area, &mut buf, &Theme::default());
        (0..h)
            .map(|y| {
                let line: String = (0..w).map(|x| buf[(x, y)].symbol()).collect();
                format!("{}\n", line.trim_end())
            })
            .collect()
    }

    fn press(a: &mut DaysApp, c: char) -> AppEffect {
        a.handle_key(KeyEvent::plain(match c {
            '\n' => KeyCode::Enter,
            c => KeyCode::Char(c),
        }))
    }

    #[test]
    fn the_days_and_what_they_leave_out() {
        let mut a = app("/w/api");
        insta::assert_snapshot!("agent-days", render(&mut a, 100, 14));
        press(&mut a, 'a');
        let screen = render(&mut a, 100, 14);
        assert!(screen.contains("Write tests"), "{screen}");
        assert!(!screen.contains("automatic not shown"), "{screen}");
        press(&mut a, 'm');
        let screen = render(&mut a, 100, 14);
        assert!(screen.contains("Wednesday, 16 December  1"), "{screen}");
        // The last one, in a window too low for all.
        a.handle_key(KeyEvent::plain(KeyCode::End));
        assert!(render(&mut a, 100, 8).contains("Older"));
        a.handle_key(KeyEvent::plain(KeyCode::Home));
        assert!(render(&mut a, 100, 8).contains("today  1"));
        assert_eq!(press(&mut a, 'q'), AppEffect::Close);
    }

    #[test]
    fn from_an_entry_to_its_folder() {
        let dir = tempfile::tempdir().expect("tempdir");
        let folder = dir.path().display().to_string();
        let mut a = app(&folder);
        assert_eq!(
            press(&mut a, '\n'),
            AppEffect::Command(format!("review.open {folder}"))
        );
        assert_eq!(
            press(&mut a, 'f'),
            AppEffect::Command(format!("files.open {folder}"))
        );
        // Gone, and not known.
        press(&mut a, 'j');
        assert_eq!(press(&mut a, '\n'), AppEffect::Redraw);
        assert!(render(&mut a, 100, 14).contains("is not there any more"));
        press(&mut a, 'j');
        press(&mut a, '\n');
        assert!(render(&mut a, 100, 14).contains("does not say which folder"));
        // A click selects, a second one opens.
        render(&mut a, 100, 14);
        let click = |y| MouseEvent {
            kind: MouseKind::Down(MouseButton::Left),
            x: 30,
            y,
            mods: termos_core::input::Mods::empty(),
        };
        a.handle_key(KeyEvent::plain(KeyCode::Home));
        // Also where it is selected already.
        assert_eq!(a.handle_mouse(click(3)), AppEffect::Redraw);
        assert_eq!(
            a.handle_mouse(click(3)),
            AppEffect::Command(format!("review.open {folder}"))
        );
    }

    /// In a narrow window too, what it was about can be read.
    #[test]
    fn titles_have_room() {
        let read: ReadDays = Arc::new(|_, last| Days {
            days: vec![Day {
                date: last,
                items: vec![item(
                    "TermOS's agent",
                    "Fix the login form so that it asks twice",
                    "/home/someone/projects/a-long-name/api",
                    0,
                    false,
                )],
            }],
            ..Days::default()
        });
        let mut a = with(read);
        for (w, title, folder) in [
            (
                120,
                "Fix the login form so that it asks twice",
                "…/projects/a-long-name/api",
            ),
            (80, "Fix the login form so that…", "…/a-long-name/api"),
            (60, "Fix the login form so …", "…/api"),
            (40, "Fix the logi…", ""),
        ] {
            let screen = render(&mut a, w, 9);
            let row = screen.lines().nth(3).expect("a row");
            assert!(row.contains(title), "{w}: {row}");
            assert!(row.trim_end().ends_with(folder), "{w}: {row}");
        }
        // Whole for the one selected.
        assert!(render(&mut a, 90, 9).contains(
            "\n Fix the login form so that it asks twice  /home/someone/projects/a-long-name/api\n"
        ));
        assert_eq!(short_folder("/数据/项目".as_ref(), 6), "…/项目");
        assert_eq!(short_folder("/数据/项目".as_ref(), 5), "");
    }

    /// What is selected stays selected when others come in before it, and
    /// what the settings forbid goes at once.
    #[test]
    fn the_list_changes_under_the_selection() {
        let n = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = Arc::clone(&n);
        let read: ReadDays = Arc::new(move |_, last| {
            let looks = count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut items = vec![item("Codex", "Mine", "/tmp", looks as i64, false)];
            for i in 0..looks {
                items.insert(0, item("Codex", &format!("New {i}"), "/w", 9, false));
            }
            items.insert(0, item("Codex", "By a script", "/w", 9, true));
            Days {
                days: vec![Day { date: last, items }],
                ..Days::default()
            }
        });
        let mut a = with(read);
        let selected = |a: &DaysApp| a.items()[a.selected].title.clone();
        assert_eq!(selected(&a), "Mine");
        press(&mut a, 'a');
        assert_eq!((selected(&a).as_str(), a.selected), ("Mine", 1));
        press(&mut a, 'r');
        assert_eq!((selected(&a).as_str(), a.selected), ("Mine", 2));
        let mut config = Config::default();
        a.config_changed(&config);
        assert_eq!(n.load(std::sync::atomic::Ordering::SeqCst), 2);
        config.center.cli_usage = false;
        a.config_changed(&config);
        assert_eq!(n.load(std::sync::atomic::Ordering::SeqCst), 3);
        assert!(!a.config.lock().expect("lock").center.cli_usage);
        // One begun before that is of no use when it ends.
        let shown = a.items().len();
        *a.inbox.lock().expect("lock") = Some((a.looks - 1, Days::default()));
        a.catch_up();
        assert_eq!(a.items().len(), shown);
    }
}
