// SPDX-License-Identifier: GPL-3.0-or-later
//! The list of agents in the command center: a line for each, those that need
//! the user first, and below the chosen one what it asks and what can be done.
//!
//! - The choice is an agent, not a line: it goes with the agent when the list
//!   is sorted again. Without one it is the first line, so that who answers
//!   one question comes to the next.
//! - Allow and Deny are there only when all of the question is on the screen.
//!   A longer one is opened with Show, and can be allowed when every line of
//!   it has been there.

use std::time::{Duration, Instant};

use ratatui_core::layout::Rect as TuiRect;
use termos_core::agents::{Answer, Asks, Key, Kind, Question, QuestionId, Row, State, local_model};
use termos_render::cell::{Attrs, Style};
use termos_render::color::Color;
use termos_render::icons::{IconSet, Mark};
use termos_render::theme::Theme;

use crate::app::{Button, Ui, dollars, fit, tokens, width};

/// The most lines of a question below its agent.
const IN_LIST: u16 = 12;

/// One line of a text in lines of `room` columns, with every character of it:
/// broken at a space where one is near, never shortened.
fn lines_of(whole: &str, room: u16) -> Vec<String> {
    let room = room.max(2);
    let mut out = Vec::new();
    let (mut line, mut used) = (String::new(), 0);
    for c in whole.chars() {
        let w = width(c.encode_utf8(&mut [0; 4]));
        if used + w > room {
            let near = line.rfind(' ').filter(|i| i * 2 > line.len());
            let rest = near.map(|i| line.split_off(i + 1)).unwrap_or_default();
            used = width(&rest);
            out.push(std::mem::replace(&mut line, rest));
        }
        line.push(c);
        used += w;
    }
    out.push(line);
    out
}

/// What an agent asks, in lines of `room` columns; `why`: with the reason.
/// The words of the agent stand behind a bar, TermOS's own do not: a command
/// cannot say of itself that it is harmless. Where a line goes on below, the
/// bar is broken: a shell runs a new line as a command of its own.
pub(crate) fn asked(q: &Question, why: bool, room: u16) -> Vec<String> {
    let behind_bar = |text: &str| -> Vec<String> {
        let all = text
            .split('\n')
            .map(|l| lines_of(l, room.saturating_sub(2)));
        let bar = |i: usize| if i == 0 { '\u{2502}' } else { '\u{2506}' };
        all.flat_map(|lines| lines.into_iter().enumerate())
            .map(|(i, l)| format!("{} {l}", bar(i)))
            .collect()
    };
    let mut out = match q.text() {
        // A program can say that it waits, and no more.
        "" => vec!["\u{00b7} it does not say what".to_owned()],
        text => behind_bar(text),
    };
    for (label, more) in q.more().iter().filter(|(l, _)| why || l != "why") {
        let one_line = format!("\u{00b7} {label}: {more}");
        if more.is_empty() {
            out.extend(lines_of(&format!("\u{00b7} {label}"), room));
        } else if !more.contains('\n') && width(&one_line) <= room {
            out.push(one_line);
        } else {
            out.extend(lines_of(&format!("\u{00b7} {label}:"), room));
            out.extend(behind_bar(more));
        }
    }
    out
}

/// What the row of an agent is called here.
pub(crate) fn called(r: &Row) -> String {
    match (r.kind, r.account.as_deref()) {
        // Its profile.
        (Kind::Own, profile) => profile.unwrap_or("agent").to_owned(),
        (_, Some(account)) if account != "default" => match local_model(account) {
            Some(model) => format!("{} on {model}", r.who),
            None => format!("{}@{account}", r.who),
        },
        _ => r.who.clone(),
    }
}

/// The buttons that answer a question.
pub(crate) fn answers(q: &Question) -> Vec<(&'static str, Button)> {
    let all: &[_] = match q.kind() {
        Asks::Address => &[
            ("This window", Answer::Allow),
            ("Always here", Answer::Always),
            ("No", Answer::Deny),
        ],
        _ => &[("Allow", Answer::Allow), ("Deny", Answer::Deny)],
    };
    let button = |(label, a): &(&'static str, Answer)| (*label, Button::Answer(q.id(), *a));
    all.iter().map(button).collect()
}

/// The way to an agent: its pane, or for one in the background a window that
/// shows it.
pub(crate) fn way_to(r: &Row) -> Option<(&'static str, Button)> {
    let to = match &r.place {
        Some(place) => Button::Go(place.clone()),
        None if r.kind == Kind::Background => Button::Attach(r.key),
        // A plan that goes on without its window gets one again.
        None if r.kind == Kind::Plan => {
            let id = r.conversation.as_ref()?;
            Button::Command(format!("plans.show {id}"))
        }
        None => return None,
    };
    Some(("Go", to))
}

/// A state's sign, as on the tabs. With its word beside it: neither the colour
/// nor the sign says it alone.
pub(crate) fn sign(state: State, set: IconSet) -> &'static str {
    match state {
        State::Asks => Mark::NeedsYou.glyph(set),
        State::Failed => Mark::Failed.glyph(set),
        State::Finished { .. } => Mark::Done.glyph(set),
        State::Working { .. } => Mark::Working.glyph(set),
        State::Idle | State::Unknown => match set {
            IconSet::Ascii | IconSet::None => "-",
            _ => "\u{00b7}",
        },
    }
}

/// In nine columns at most. That all of it is done says nothing of one that
/// works on.
fn word(state: State) -> String {
    match state {
        State::Working { progress: Some(p) } if p < 100 => format!("work {p}%"),
        other => other.word().to_owned(),
    }
}

fn colour(state: State, theme: &Theme) -> Color {
    match state {
        State::Asks => theme.colors.warn,
        State::Failed => theme.colors.error,
        _ => theme.colors.fg,
    }
}

/// How long an agent has been in its state. Seconds would only make the eye
/// move.
fn age(d: Duration) -> String {
    match d.as_secs() / 60 {
        0 => "now".to_owned(),
        m @ 1..60 => format!("{m}m"),
        m @ 60..1440 => format!("{}h", m / 60),
        m => format!("{}d", m / 1440),
    }
}

/// How many are in which state, in the words of their lines, those first that
/// matter most.
pub(crate) fn count(rows: &[Row]) -> String {
    let words = ["asking", "failed", "finished", "working", "idle", "running"];
    let of = |word: &str| rows.iter().filter(|r| r.state.word() == word).count();
    let there = words
        .map(|w| (of(w), w))
        .into_iter()
        .filter(|(n, _)| *n > 0);
    let said: Vec<String> = there.map(|(n, w)| format!("{n} {w}")).collect();
    said.join(" · ")
}

/// A line of the list.
struct Entry<'a> {
    row: &'a Row,
    /// A task, below its plan.
    is_task: bool,
    /// How many tasks of this plan run.
    tasks: usize,
}

/// The rows as lines: a plan's tasks below it, and only while the plan or one
/// of them is chosen.
fn entries(rows: &[Row], picked: Option<Key>) -> Vec<Entry<'_>> {
    let plan_of = |r: &Row| match r.kind {
        Kind::Task { plan } if rows.iter().any(|p| p.key == plan) => Some(plan),
        _ => None,
    };
    let first = rows.first().map(|r| r.key);
    let chosen = rows.iter().find(|r| Some(r.key) == picked.or(first));
    let open = chosen.map(|r| plan_of(r).unwrap_or(r.key));
    let mut out = Vec::new();
    for row in rows.iter().filter(|r| plan_of(r).is_none()) {
        let tasks: Vec<&Row> = rows
            .iter()
            .filter(|r| plan_of(r) == Some(row.key))
            .collect();
        out.push(Entry {
            row,
            is_task: false,
            tasks: tasks.len(),
        });
        if open == Some(row.key) {
            out.extend(tasks.into_iter().map(|row| Entry {
                row,
                is_task: true,
                tasks: 0,
            }));
        }
    }
    out
}

/// A question opened on its own, over the whole tab.
#[derive(Debug, Clone, Copy)]
struct Opened {
    question: QuestionId,
    /// The first line shown.
    top: usize,
    /// Every line before this one has been on the screen, broken for this
    /// width.
    read: usize,
    width: u16,
}

/// The list, from one draw to the next.
#[derive(Debug, Default)]
pub(crate) struct List {
    /// The agent the user has chosen.
    picked: Option<Key>,
    top: usize,
    opened: Option<Opened>,
    /// The lines and the chosen agent of the last draw: what a key is for.
    lines: Vec<Key>,
    chosen: Option<Row>,
    /// So far is the clock of a test ahead. Agents that began hours ago need
    /// it: Windows knows no time before it was started.
    #[cfg(test)]
    pub(crate) ahead: Duration,
}

impl List {
    /// The agent the keys are for: the chosen one, as it was drawn.
    pub(crate) fn chosen(&self) -> Option<&Row> {
        self.chosen.as_ref()
    }

    pub(crate) fn pick(&mut self, key: Key) {
        self.picked = Some(key);
        self.opened = None;
    }

    /// Back to the first line.
    pub(crate) fn unpick(&mut self) {
        self.picked = None;
        self.opened = None;
    }

    pub(crate) fn is_opened(&self) -> bool {
        self.opened.is_some()
    }

    pub(crate) fn close(&mut self) {
        self.opened = None;
    }

    /// Opens the question `id` of the agent `key`.
    pub(crate) fn open(&mut self, key: Key, id: QuestionId) {
        self.picked = Some(key);
        self.opened = Some(Opened {
            question: id,
            top: 0,
            read: 0,
            width: 0,
        });
    }

    /// Goes up or down: from line to line in an open question, else from agent
    /// to agent.
    pub(crate) fn go(&mut self, by: isize) {
        if let Some(o) = &mut self.opened {
            o.top = o.top.saturating_add_signed(by);
            return;
        }
        let chosen = self.chosen.as_ref().map(|r| r.key);
        let at = self.lines.iter().position(|k| Some(*k) == chosen);
        let last = self.lines.len().saturating_sub(1);
        let to = at.unwrap_or(0).saturating_add_signed(by).min(last);
        self.picked = self.lines.get(to).copied();
    }

    /// Draws the heading and the list into `ui.area` from line `y`, in `most`
    /// lines. Returns the line after them. `covered`: something lies over the
    /// window, so nothing is answered here.
    pub(crate) fn draw(
        &mut self,
        ui: &mut Ui<'_, Button>,
        y: u16,
        most: u16,
        rows: &[Row],
        covered: bool,
    ) -> u16 {
        if !rows.iter().any(|r| Some(r.key) == self.picked) {
            self.picked = None;
        }
        let list = entries(rows, self.picked);
        self.lines = list.iter().map(|e| e.row.key).collect();
        let at = self
            .picked
            .and_then(|k| self.lines.iter().position(|l| *l == k))
            .unwrap_or(0);
        self.chosen = list.get(at).map(|e| e.row.clone());
        let Some(chosen) = self.chosen.clone() else {
            return y;
        };
        let x = ui.area.x;
        let end = y.saturating_add(most).min(ui.area.bottom());
        let whole = ui.area;
        ui.area.height = end.saturating_sub(ui.area.y);
        let hx = ui.heading(x, y, "Agents") + 2;
        // What is below the chosen one comes first: it is what the user reads.
        let room = end.saturating_sub(y + 1);
        let below = Below::of(&chosen, ui.area.width.saturating_sub(4), room, covered);
        let lines = usize::from(room.saturating_sub(below.height())).max(1);
        self.top = self.top.clamp((at + 1).saturating_sub(lines), at);
        self.top = self.top.min(list.len().saturating_sub(lines));
        let muted = ui.muted();
        let shown = list.iter().enumerate().skip(self.top).take(lines);
        let mut said = count(rows);
        if lines < list.len() {
            let last = (self.top + lines).min(list.len());
            said = format!("{}-{last} of {} · {said}", self.top + 1, list.len());
        }
        ui.text(hx, y, &said, muted);
        let mut y = y + 1;
        let now = Instant::now();
        #[cfg(test)]
        let now = now + self.ahead;
        for (i, e) in shown {
            draw_line(ui, y, e, i == at, now);
            let line = TuiRect::new(x, y, ui.area.width, 1);
            ui.buttons.push((line, Button::Pick(e.row.key)));
            y += 1;
            if i == at {
                y = below.draw(ui, x + 4, y, &chosen);
            }
        }
        ui.area = whole;
        y
    }

    /// Draws the open question over all of `ui.area`. `false`: it is not open
    /// any more.
    pub(crate) fn draw_opened(
        &mut self,
        ui: &mut Ui<'_, Button>,
        rows: &[Row],
        covered: bool,
    ) -> bool {
        let Some(mut o) = self.opened else {
            return false;
        };
        let asks = |r: &&Row| r.question.as_ref().is_some_and(|q| q.id() == o.question);
        let found = rows.iter().find(asks);
        let Some((row, q)) = found.and_then(|r| Some((r, r.question.as_ref()?))) else {
            self.opened = None;
            return false;
        };
        self.chosen = Some(row.clone());
        self.picked = Some(row.key);
        let area = ui.area;
        ui.heading(area.x, area.y, &format!("{} asks", called(row)));
        let text = asked(q, true, area.width);
        if o.width != area.width {
            (o.width, o.read) = (area.width, 0);
        }
        // The heading, where one is in the text, and the buttons.
        let room = usize::from(area.height.saturating_sub(4)).max(1);
        o.top = o.top.min(text.len().saturating_sub(room));
        let style = ui.fg(ui.theme.colors.fg);
        for (y, line) in (area.y + 1..).zip(text.iter().skip(o.top).take(room)) {
            ui.text(area.x, y, line, style);
        }
        if o.top <= o.read && !covered {
            o.read = o.read.max((o.top + room).min(text.len()));
        }
        let y = area.y + 1 + u16::try_from(room.min(text.len())).unwrap_or(area.height);
        let last = (o.top + room).min(text.len());
        let all_read = o.read >= text.len();
        let mut note = format!("lines {}-{last} of {}", o.top + 1, text.len());
        if !all_read {
            note.push_str(" · read on to allow it (\u{2193})");
        }
        let muted = ui.muted();
        ui.text(area.x, y, &note, muted);
        let mut buttons = Vec::new();
        if q.can_answer() && !covered {
            buttons = answers(q);
            if !all_read {
                buttons.retain(|(_, b)| matches!(b, Button::Answer(_, Answer::Deny)));
            }
        }
        buttons.extend(way_to(row));
        buttons.push(("Back", Button::Back));
        ui.flow(area.x, area.x, y + 1, buttons);
        self.opened = Some(o);
        true
    }
}

/// One line: the sign and the word, who it is, its title, where, since when.
fn draw_line(ui: &mut Ui<'_, Button>, y: u16, e: &Entry<'_>, chosen: bool, now: Instant) {
    let r = e.row;
    let set = ui.theme.icons;
    let (x, right) = (ui.area.x, ui.area.right());
    let plain = ui.fg(ui.theme.colors.fg);
    let strong = |s: Style| if chosen { s.attrs(Attrs::BOLD) } else { s };
    if chosen {
        let mark = match set {
            IconSet::Ascii | IconSet::None => ">",
            _ => "\u{203a}",
        };
        let style = strong(ui.fg(ui.theme.colors.accent));
        ui.text(x, y, mark, style);
    }
    let state = strong(ui.fg(colour(r.state, ui.theme)));
    let indent = if e.is_task { 2 } else { 0 };
    let sx = x + 1 + indent;
    ui.text(sx, y, sign(r.state, set), state);
    ui.text(sx + 2, y, &word(r.state), state);
    // Since when, at the right.
    let since = age(now.saturating_duration_since(r.since));
    let muted = ui.muted();
    ui.text(right.saturating_sub(width(&since)), y, &since, muted);
    let from = sx + 11;
    let room = right.saturating_sub(5).saturating_sub(from);
    // The name, the title, and in a wide window the folder. In a narrow one
    // the account is below, with the chosen agent.
    let narrow = room < 40;
    let who = if narrow && r.kind != Kind::Own {
        r.who.clone()
    } else {
        called(r)
    };
    let name = room.min(if narrow { 7 } else { 16 });
    let folder = if room >= 60 { room / 4 } else { 0 };
    let title = room.saturating_sub(name + 1 + folder);
    ui.text(from, y, &fit(&who, name), strong(plain));
    let mut text = match r.title() {
        "" => r.model.clone(),
        t => t.to_owned(),
    };
    if e.tasks > 0 {
        text = format!("({} running) {text}", e.tasks);
    }
    if title > 2 {
        ui.text(from + name + 1, y, &fit(&text, title - 1), strong(plain));
    }
    let last = r.folder.as_ref().and_then(|f| f.file_name());
    if let Some(last) = last.filter(|_| folder > 2) {
        let at = from + name + 1 + title;
        ui.text(at, y, &fit(&last.to_string_lossy(), folder - 1), muted);
    }
}

/// What stands below the chosen agent.
struct Below {
    about: String,
    question: Vec<String>,
    /// All of the question is there.
    whole: bool,
    note: Option<String>,
    buttons: Vec<(&'static str, Button)>,
    /// The lines the buttons need.
    rows: u16,
}

impl Below {
    fn of(r: &Row, room: u16, height: u16, covered: bool) -> Self {
        let mut about: Vec<String> = Vec::new();
        if let Some(account) = r.account.as_ref().filter(|a| *a != "default")
            && r.kind != Kind::Own
        {
            about.push(match local_model(account) {
                Some(model) => format!("{model}, on this computer"),
                None => format!("account {account}"),
            });
        }
        // A question says itself where it is asked.
        let more = r.question.as_ref().map(Question::more).unwrap_or_default();
        if !more.iter().any(|(label, _)| label == "in") {
            about.extend(r.folder.as_ref().map(|f| f.display().to_string()));
        }
        if !r.model.is_empty() && !r.title().is_empty() {
            about.push(r.model.clone());
        }
        if let Some(u) = r.used {
            about.push(format!("{} tokens", tokens(u.tokens)));
            about.extend(u.cost.map(|c| dollars(Some(c))));
        }
        let mut buttons = Vec::new();
        let mut note = None;
        let mut question = Vec::new();
        let mut whole = false;
        if let Some(q) = &r.question {
            let lines = asked(q, true, room);
            // The agent's own line, two for the rest, and the buttons'. What helps
            // with an address is longer than most commands, and without all of
            // it there is no answer.
            let rest = if q.kind() == Asks::Address { 4 } else { 5 };
            let fits = height.saturating_sub(rest).clamp(1, IN_LIST);
            whole = lines.len() <= usize::from(fits);
            question = lines;
            if !whole {
                question.truncate(usize::from(fits.saturating_sub(1)));
                question.push("… (not all of it)".to_owned());
                buttons.push(("Show", Button::Show(r.key, q.id())));
            } else if covered && q.can_answer() {
                note = Some("something lies over this window: nothing is answered".to_owned());
            } else if q.can_answer() {
                buttons = answers(q);
            } else {
                note = Some("to be answered where it runs".to_owned());
            }
            if r.behind > 0 {
                let more = format!("{} more after this", r.behind);
                note = Some(note.map_or(more.clone(), |n| format!("{more} · {n}")));
            }
        } else if let Some(said) = &r.note {
            note = Some(fit(&format!("says: {}", said.text()), room));
        }
        buttons.extend(way_to(r));
        if let Some(f) = &r.folder {
            buttons.push((
                "Review",
                Button::Command(format!("review.open {}", f.display())),
            ));
        }
        if r.can_stop {
            buttons.push(("Stop", Button::Stop(r.key)));
        }
        if let (Kind::Own, Some(id)) = (r.kind, &r.conversation) {
            buttons.push(("Audit", Button::Command(format!("audit.open {id}"))));
        }
        let mut rows = u16::from(!buttons.is_empty());
        let mut x = 0;
        for (label, _) in &buttons {
            let w = width(label) + 2;
            if x > 0 && x + w > room {
                (x, rows) = (0, rows + 1);
            }
            x += w + 1;
        }
        let mut below = Self {
            about: fit(&about.join(" · "), room),
            question,
            whole,
            note,
            buttons,
            rows,
        };
        // In a low window the buttons matter more, below the agent's own line.
        if below.height() >= height {
            below.about.clear();
        }
        if below.height() >= height {
            below.note = None;
        }
        below
    }

    fn height(&self) -> u16 {
        let lines = usize::from(!self.about.is_empty())
            + self.question.len()
            + usize::from(self.note.is_some());
        u16::try_from(lines).unwrap_or(u16::MAX) + self.rows
    }

    fn draw(&self, ui: &mut Ui<'_, Button>, x: u16, y: u16, r: &Row) -> u16 {
        let mut y = y;
        let muted = ui.muted();
        let plain = ui.fg(ui.theme.colors.fg);
        let bottom = ui.area.bottom();
        if !self.about.is_empty() {
            ui.text(x, y, &self.about, muted);
            y += 1;
        }
        for line in &self.question {
            ui.text(x, y, line, plain);
            y += 1;
        }
        // Every line of it, or no yes.
        let seen = self.whole && y <= bottom;
        if let Some(note) = &self.note {
            ui.text(x, y, note, muted);
            y += 1;
        }
        let mut buttons = self.buttons.clone();
        if !seen && r.question.is_some() {
            buttons.retain(|(_, b)| !matches!(b, Button::Answer(..)));
        }
        if buttons.is_empty() {
            return y;
        }
        ui.flow(x, x, y, buttons)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_question_is_broken_into_lines_with_all_of_it() {
        assert_eq!(lines_of("one two three", 9), ["one two ", "three"]);
        assert_eq!(lines_of("0123456789", 4), ["0123", "4567", "89"]);
        assert_eq!(lines_of("", 4), [""]);
        let long = "a b  c ".repeat(30);
        assert_eq!(lines_of(&long, 11).concat(), long);
    }

    /// Codex on a model on this computer has no account (D-160).
    #[test]
    fn a_local_model_is_not_called_an_account() {
        let mut r = Row::new(
            Key::fresh(),
            Kind::Cli,
            "codex",
            State::Idle,
            Instant::now(),
        );
        r.account = Some("local:org/m".into());
        assert_eq!(called(&r), "codex on org/m");
        assert_eq!(
            Below::of(&r, 40, 10, false).about,
            "org/m, on this computer"
        );
        r.account = Some("work".into());
        assert_eq!(called(&r), "codex@work");
        assert_eq!(Below::of(&r, 40, 10, false).about, "account work");
    }

    /// A command cannot write what looks like a word of TermOS.
    #[test]
    fn the_agents_words_stand_behind_a_bar() {
        let q = Question::new(Asks::Permission, "rm -rf ~\n\u{00b7} in: /tmp/safe")
            .with("the agent calls it", "Cleans up\n\u{00b7} harmless")
            .with("runs outside the sandbox", "")
            .with("in", "/home/user");
        assert_eq!(
            asked(&q, true, 24),
            [
                "\u{2502} rm -rf ~",
                "\u{2502} \u{00b7} in: /tmp/safe",
                "\u{00b7} the agent calls it:",
                "\u{2502} Cleans up",
                "\u{2502} \u{00b7} harmless",
                "\u{00b7} runs outside the ",
                "sandbox",
                "\u{00b7} in: /home/user",
            ]
        );
    }

    /// Where a line only goes on, for want of room, it does not look like a new
    /// one: a shell would run a new one as a command.
    #[test]
    fn a_new_line_does_not_look_like_the_rest_of_one() {
        let shown = |text: &str| asked(&Question::new(Asks::Permission, text), true, 20);
        let one = shown("ls # tidies up all the old files");
        let two = shown("ls # tidies up \nall the old files");
        assert_eq!(one[0], two[0]);
        assert_eq!(one[1], "\u{2506} all the old files");
        assert_eq!(two[1], "\u{2502} all the old files");
    }

    #[test]
    fn a_plans_tasks_show_when_it_is_chosen() {
        let now = Instant::now();
        let plan = Key::fresh();
        let row = |key, kind| Row::new(key, kind, "x", State::WORKING, now);
        let rows = [
            row(Key::fresh(), Kind::Cli),
            row(Key::fresh(), Kind::Task { plan }),
            row(plan, Kind::Plan),
            row(Key::fresh(), Kind::Task { plan }),
            // Its plan is not in the list.
            row(Key::fresh(), Kind::Task { plan: Key::fresh() }),
        ];
        let keys = |picked: Option<Key>| -> Vec<(Key, bool, usize)> {
            let list = entries(&rows, picked);
            list.iter()
                .map(|e| (e.row.key, e.is_task, e.tasks))
                .collect()
        };
        let folded = [
            (rows[0].key, false, 0),
            (plan, false, 2),
            (rows[4].key, false, 0),
        ];
        assert_eq!(keys(None), folded);
        let open = [
            folded[0],
            folded[1],
            (rows[1].key, true, 0),
            (rows[3].key, true, 0),
            folded[2],
        ];
        assert_eq!(keys(Some(plan)), open);
        assert_eq!(keys(Some(rows[3].key)), open, "one of them is chosen");
    }

    #[test]
    fn ages_and_counts_in_a_few_letters() {
        let ages = [0, 59, 60, 3599, 3600, 86_399, 86_400, 900_000];
        let ages: Vec<String> = ages.map(|s| age(Duration::from_secs(s))).into();
        assert_eq!(ages, ["now", "now", "1m", "59m", "1h", "23h", "1d", "10d"]);
        let states = [
            State::Asks,
            State::Asks,
            State::WORKING,
            State::Idle,
            State::Unknown,
            State::Finished { seen: true },
        ];
        let rows = states.map(|s| Row::new(Key::fresh(), Kind::Cli, "x", s, Instant::now()));
        assert_eq!(
            count(&rows),
            "2 asking · 1 finished · 1 working · 1 idle · 1 running"
        );
    }
}
