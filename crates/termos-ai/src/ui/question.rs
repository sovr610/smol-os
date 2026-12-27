// SPDX-License-Identifier: GPL-3.0-or-later
//! What an MCP server asks, in the agent's window (D-161): a form to fill in,
//! or a page to open. What is typed here is only here until it is sent: not on
//! the message line, not in the view, and gone with the question.

use super::*;
use crate::agent::Shown;
use crate::mcp::questions::{Answer, Ask, Field, Form, Given, Kind, Page};

/// The form as far as it is filled in.
pub(super) struct Draft {
    id: QuestionId,
    fields: Vec<Filled>,
    /// The row with the keys: a field, then Send, then Decline.
    at: usize,
    /// What is wrong with which field.
    error: Option<(usize, String)>,
    /// It is answered, and stays until the session has taken the answer.
    is_sent: bool,
    /// The first of its rows in the window; `None`: so that the row with the
    /// keys can be seen.
    from: Option<usize>,
    drawn: Drawn,
}

/// How it was drawn the last time.
#[derive(Default)]
struct Drawn {
    from: usize,
    /// The rows there is room for, and those there are.
    room: usize,
    all: usize,
    /// What the keys act on was there: a row, or the whole end of an address.
    sees: bool,
}

enum Filled {
    Text(LineEdit),
    YesNo(Option<bool>),
    One(Option<usize>),
    Many { picked: Vec<bool>, at: usize },
}

/// What a key leads to.
pub(super) enum Act {
    Nothing,
    Redraw,
    Answer(Answer),
    Do(AppEffect),
}

impl Filled {
    fn new(field: &Field) -> Self {
        let line = |text: String| {
            let mut line = LineEdit::default();
            line.insert(&text);
            Self::Text(line)
        };
        match &field.kind {
            Kind::Text { first, .. } => line(first.clone()),
            Kind::Number { first, .. } => line(first.map(|n| n.to_string()).unwrap_or_default()),
            Kind::Whole { first, .. } => line(first.map(|n| n.to_string()).unwrap_or_default()),
            Kind::YesNo { first } => Self::YesNo(*first),
            Kind::One { first, .. } => Self::One(*first),
            Kind::Many { choices, first, .. } => Self::Many {
                picked: (0..choices.len()).map(|n| first.contains(&n)).collect(),
                at: 0,
            },
        }
    }

    fn given(&self) -> Given {
        match self {
            Self::Text(line) => Given::Text(line.text.clone()),
            Self::YesNo(b) => b.map_or(Given::Nothing, Given::YesNo),
            Self::One(n) => n.map_or(Given::Nothing, Given::One),
            Self::Many { picked, .. } => {
                let all = picked.iter().enumerate();
                Given::Many(all.filter(|(_, p)| **p).map(|(n, _)| n).collect())
            }
        }
    }

    /// Whether it was a key for this field.
    fn key(&mut self, field: &Field, k: KeyEvent) -> bool {
        let back = k.code == KeyCode::Left;
        let turns = back || matches!(k.code, KeyCode::Right | KeyCode::Char(' '));
        let clears = matches!(k.code, KeyCode::Backspace | KeyCode::Delete);
        match (self, &field.kind) {
            (Self::Text(line), _) => return line.key(k),
            (Self::YesNo(b), _) if turns => *b = Some(!b.unwrap_or(false)),
            (Self::YesNo(b), _) if clears => *b = None,
            (Self::One(n), Kind::One { choices, .. }) if turns => {
                *n = Some(turned(*n, choices.len(), back));
            }
            (Self::One(n), _) if clears => *n = None,
            (Self::Many { picked, at }, _) => match k.code {
                KeyCode::Char(' ') => {
                    if let Some(p) = picked.get_mut(*at) {
                        *p = !*p;
                    }
                }
                _ if turns => *at = turned(Some(*at), picked.len(), back),
                _ => return false,
            },
            _ => return false,
        }
        true
    }
}

/// The choice beside `n`, around the ends.
fn turned(n: Option<usize>, all: usize, back: bool) -> usize {
    let all = all.max(1);
    match (n, back) {
        (None, false) => 0,
        (None, true) => all - 1,
        (Some(n), false) => (n + 1) % all,
        (Some(n), true) => (n + all - 1) % all,
    }
}

impl Draft {
    /// For the question `shown`: the one there is, or an empty one.
    pub(super) fn of(before: Option<Self>, shown: &Shown) -> Self {
        if let Some(d) = before.filter(|d| d.id == shown.id) {
            return d;
        }
        let fields = match &shown.ask {
            Ask::Form(f) => f.fields.iter().map(Filled::new).collect(),
            Ask::Page(_) => Vec::new(),
        };
        Self {
            id: shown.id,
            fields,
            at: 0,
            error: None,
            is_sent: false,
            // The server's words come first, however many there are.
            from: Some(0),
            drawn: Drawn::default(),
        }
    }

    /// Moves so many rows through a question that has not all of its rows in
    /// the window. `false`: it has.
    pub(super) fn scroll(&mut self, rows: isize) -> bool {
        let last = self.drawn.all.saturating_sub(self.drawn.room);
        if last > 0 {
            self.from = Some(self.drawn.from.saturating_add_signed(rows).min(last));
        }
        last > 0
    }

    pub(super) fn page(&self) -> isize {
        isize::try_from(self.drawn.room.max(2) - 1).unwrap_or(1)
    }

    pub(super) fn key(&mut self, ask: &Ask, k: KeyEvent) -> Act {
        if self.is_sent {
            return Act::Nothing;
        }
        let is_text = matches!(self.fields.get(self.at), Some(Filled::Text(_)))
            && matches!(k.code, KeyCode::Char(_));
        let is_no = matches!(ask, Ask::Page(_)) && k == KeyEvent::ch('n');
        let from = self.from.take();
        // Nobody answers what is not in the window: the key brings it there.
        if !(self.drawn.sees || is_text || is_no) {
            return Act::Redraw;
        }
        let act = match ask {
            Ask::Form(f) => self.key_form(f, k),
            Ask::Page(p) => key_page(p, k),
        };
        self.is_sent = matches!(act, Act::Answer(_));
        if matches!(act, Act::Nothing | Act::Do(_)) {
            self.from = from;
        }
        act
    }

    pub(super) fn paste(&mut self, text: &str) -> bool {
        let Some(Filled::Text(line)) = self.fields.get_mut(self.at) else {
            return false;
        };
        line.insert(text);
        self.error = None;
        self.from = None;
        true
    }

    fn key_form(&mut self, form: &Form, k: KeyEvent) -> Act {
        let send = form.fields.len();
        let rows = send + 2;
        let plain = k.mods.is_empty() || k.mods == Mods::SHIFT;
        let back = k.code == KeyCode::BackTab
            || k.code == KeyCode::Up
            || k.code == KeyCode::Tab && k.mods == Mods::SHIFT;
        match k.code {
            _ if back && plain => self.at = (self.at + rows - 1) % rows,
            KeyCode::Tab | KeyCode::Down if plain => self.at = (self.at + 1) % rows,
            KeyCode::Enter if k.mods.is_empty() => {
                if self.at == send {
                    return self.send(form);
                }
                if self.at > send {
                    return Act::Answer(Answer::Decline);
                }
                // Not sent from here: who presses Enter after a word has not
                // seen the rest yet.
                self.at += 1;
            }
            _ => {
                let field = form.fields.get(self.at);
                let filled = self.fields.get_mut(self.at);
                let Some((filled, field)) = filled.zip(field) else {
                    return Act::Nothing;
                };
                if !filled.key(field, k) {
                    return Act::Nothing;
                }
                self.error = None;
            }
        }
        Act::Redraw
    }

    fn send(&mut self, form: &Form) -> Act {
        let given: Vec<Given> = self.fields.iter().map(Filled::given).collect();
        match form.content(&given) {
            Ok(content) => Act::Answer(Answer::Accept(Some(content))),
            Err((n, why)) => {
                self.at = n;
                self.error = Some((n, why));
                Act::Redraw
            }
        }
    }
}

fn key_page(page: &Page, k: KeyEvent) -> Act {
    match k.code {
        KeyCode::Char('o') if k.mods.is_empty() => {
            if termos_render::link::allowed(&page.url) {
                Act::Do(AppEffect::OpenUrl(page.url.clone()))
            } else {
                Act::Do(AppEffect::Notify(
                    "The address is too long to be opened from here: c copies it.".into(),
                ))
            }
        }
        KeyCode::Char('c') if k.mods.is_empty() => Act::Do(AppEffect::Copy(page.url.clone())),
        KeyCode::Char('n') if k.mods.is_empty() => Act::Answer(Answer::Decline),
        KeyCode::Enter if k.mods.is_empty() => Act::Answer(Answer::Accept(None)),
        _ => Act::Nothing,
    }
}

/// The question at the lower end of `area`, and the rows it takes there.
pub(super) fn draw(
    buf: &mut Buffer,
    area: TuiRect,
    shown: &Shown,
    draft: &mut Draft,
    hasty: bool,
    theme: &Theme,
) -> u16 {
    let width = area.width;
    let muted = style(theme, |t| t.overlay_muted);
    let bold = style(theme, |t| Style::new().fg(t.colors.fg).bold());
    let para = |text: &str, st: TuiStyle| wrap(text, width, st, Span::raw(""), "");
    // The server's words stand behind a bar: they could be made to look like
    // TermOS's.
    let its = |text: &str| {
        let mark = Span::styled("▎ ", fg(theme, |c| c.warn));
        wrap(text, width, fg(theme, |c| c.fg), mark, "▎ ")
    };
    let bar = Span::styled("─".repeat(usize::from(width)), fg(theme, |c| c.warn));
    let mut head = vec![Line::from(bar)];
    let more = match shown.more {
        0 => String::new(),
        n => format!(" ({n} more after this)"),
    };
    let server = &shown.server;
    // What the keys act on: its first row, and the one after its last.
    let mut focus = 0..0;
    let mut body = Vec::new();
    let keys = match &shown.ask {
        Ask::Form(form) => {
            head.extend(para(&format!("The MCP server {server} asks:{more}"), bold));
            body.extend(its(&form.message));
            for (n, field) in form.fields.iter().enumerate() {
                let is_at = n == draft.at;
                let row_at = body.len();
                if let Some(filled) = draft.fields.get(n) {
                    body.push(row(field, filled, is_at, width, theme));
                }
                let error = draft.error.as_ref().filter(|(at, _)| *at == n);
                if let Some((_, why)) = error {
                    body.extend(para(&format!("    {why}"), fg(theme, |c| c.error)));
                } else if is_at {
                    let help = help(field);
                    if !help.is_empty() {
                        body.extend(para(&format!("    {help}"), muted));
                    }
                }
                if is_at {
                    focus = row_at..body.len();
                }
            }
            for (n, what) in ["Send", "Decline"].into_iter().enumerate() {
                let is_at = form.fields.len() + n == draft.at;
                let st = if is_at {
                    style(theme, |t| t.overlay_selected)
                } else {
                    fg(theme, |c| c.fg)
                };
                body.push(Line::from(Span::styled(format!("  [ {what} ]"), st)));
                if is_at {
                    focus = body.len() - 1..body.len();
                }
            }
            "Tab, ↑↓ move · Space, ←→ choose · Enter on Send sends it · Esc cancels. Never type a \
             password or key here."
        }
        Ask::Page(page) => {
            let host = &page.host;
            head.extend(para(
                &format!("The MCP server {server} wants you to open a page at {host}:{more}"),
                bold,
            ));
            if page.looks_foreign {
                body.extend(para(
                    "The host is written in letters of another script, which can look like a name \
                     you know. This is how it is spelled for computers.",
                    fg(theme, |c| c.warn),
                ));
            }
            body.extend(its(&page.message));
            body.extend(para(&page.url, fg(theme, |c| c.accent)));
            focus = body.len() - 1..body.len();
            "o open · c copy · Enter when you are done there · n decline · Esc cancels"
        }
    };
    let keys = if hasty {
        "This has just come up: read it, then press again"
    } else {
        keys
    };
    let mut foot = para(keys, style(theme, |t| t.overlay_key));
    let most = usize::from(area.height);
    let all = body.len();
    // In a low window what the keys do is worth less than what they do it to.
    let is_low = head.len() + foot.len() + 3 > most;
    if is_low {
        foot.truncate(1);
    }
    let mut room = most.saturating_sub(head.len() + foot.len());
    let is_cut = all > room;
    if is_cut && !is_low {
        room = room.saturating_sub(1);
    }
    let end = if room > 2 {
        // And the one after it, so that it shows where it goes on.
        (focus.end + 1).min(all)
    } else {
        focus.end
    };
    let from = draft.from.unwrap_or(end.saturating_sub(room));
    let from = from.min(all.saturating_sub(room));
    let until = (from + room).min(all);
    draft.drawn = Drawn {
        from,
        room,
        all,
        sees: from <= focus.start && focus.end <= until,
    };
    if is_cut {
        let more = |arrow: &str, key: &str, rows: usize| match rows {
            0 => String::new(),
            1 => format!("{arrow} 1 more row: {key}   "),
            n => format!("{arrow} {n} more rows: {key}   "),
        };
        let text = more("↑", "PgUp", from) + &more("↓", "PgDn", all - until);
        let st = fg(theme, |c| c.warn);
        if is_low {
            foot.clear();
        }
        foot.insert(0, Line::from(Span::styled(text, st)));
    }
    let around = head.len() + foot.len();
    let height = u16::try_from(until - from + around).unwrap_or(area.height);
    let height = height.min(area.height);
    let body = body.into_iter().skip(from).take(until - from);
    let lines: Vec<Line<'static>> = head.into_iter().chain(body).chain(foot).collect();
    let top = area.y + area.height - height;
    let panel = TuiRect::new(area.x, top, width, height);
    draw_lines(buf, panel, &lines, 0);
    height
}

/// What a field has to be, in the server's words and TermOS's.
fn help(field: &Field) -> String {
    let limits = |min: Option<String>, max: Option<String>| match (min, max) {
        (Some(a), Some(b)) => format!("{a} to {b}"),
        (Some(a), None) => format!("at least {a}"),
        (None, Some(b)) => format!("at most {b}"),
        (None, None) => String::new(),
    };
    fn text<T: ToString>(n: &Option<T>) -> Option<String> {
        n.as_ref().map(ToString::to_string)
    }
    let ours = match &field.kind {
        Kind::Text {
            min, max, format, ..
        } => {
            let long = limits(text(min), text(max));
            let long = (!long.is_empty()).then(|| format!("{long} characters"));
            let like = format.map(|f| f.example().to_owned());
            like.into_iter().chain(long).collect::<Vec<_>>().join(", ")
        }
        Kind::Number { min, max, .. } => limits(text(min), text(max)),
        Kind::Whole { min, max, .. } => limits(text(min), text(max)),
        Kind::Many { min, max, .. } => {
            let so_many = limits(text(min), text(max));
            if so_many.is_empty() {
                so_many
            } else {
                format!("choose {so_many}")
            }
        }
        Kind::YesNo { .. } | Kind::One { .. } => String::new(),
    };
    let both = [field.help.clone(), ours];
    let both: Vec<String> = both.into_iter().filter(|t| !t.is_empty()).collect();
    both.join(" · ")
}

/// One field: its name and what is in it.
fn row(field: &Field, filled: &Filled, is_at: bool, width: u16, theme: &Theme) -> Line<'static> {
    let plain = fg(theme, |c| c.fg);
    let muted = style(theme, |t| t.overlay_muted);
    let picked = style(theme, |t| t.overlay_selected);
    let mark = if is_at { "› " } else { "  " };
    let must = if field.required { " (required)" } else { "" };
    // A long name leaves room for what is typed.
    let most = usize::from(width / 2).max(8);
    let mut label = field.label.clone();
    while label.width() > most {
        label.pop();
    }
    let mut spans = vec![
        Span::styled(mark.to_owned(), fg(theme, |c| c.accent)),
        Span::styled(
            format!("{label}{must}: "),
            if is_at { plain } else { muted },
        ),
    ];
    let used: usize = spans.iter().map(|s| s.content.width()).sum();
    let left = width.saturating_sub(u16::try_from(used).unwrap_or(width));
    let chosen = |text: String| {
        if is_at {
            Span::styled(format!("‹ {text} ›"), picked)
        } else {
            Span::styled(text, plain)
        }
    };
    let none = || "(nothing)".to_owned();
    match (filled, &field.kind) {
        (Filled::Text(line), _) => {
            let (text, cursor) = line.view(left, false);
            if !is_at {
                spans.push(Span::styled(text, plain));
                return Line::from(spans);
            }
            let mut before = String::new();
            let mut rest = text.chars();
            while before.width() < usize::from(cursor) {
                let Some(c) = rest.next() else { break };
                before.push(c);
            }
            let under = rest.next().unwrap_or(' ').to_string();
            spans.push(Span::styled(before, plain));
            spans.push(Span::styled(under, picked));
            spans.push(Span::styled(rest.collect::<String>(), plain));
        }
        (Filled::YesNo(b), _) => {
            let word = |b: bool| if b { "yes" } else { "no" }.to_owned();
            spans.push(chosen(b.map_or_else(none, word)));
        }
        (Filled::One(n), Kind::One { choices, .. }) => {
            let label = n.and_then(|n| choices.get(n)).map(|c| c.label.clone());
            spans.push(chosen(label.unwrap_or_else(none)));
        }
        (Filled::Many { picked: all, at }, Kind::Many { choices, .. }) => {
            // From the one with the keys on, when not all fit.
            let labels = choices.iter().zip(all).enumerate();
            let label = |c: &str, p: bool| format!("[{}] {c}", if p { "x" } else { " " });
            let long: usize = labels.clone().map(|(_, (c, _))| c.label.width() + 6).sum();
            let from = if long > usize::from(left) { *at } else { 0 };
            for (n, (c, p)) in labels.skip(from) {
                let st = if is_at && n == *at { picked } else { plain };
                spans.push(Span::styled(label(&c.label, *p), st));
                spans.push(Span::raw("  "));
            }
        }
        _ => {}
    }
    Line::from(spans)
}
