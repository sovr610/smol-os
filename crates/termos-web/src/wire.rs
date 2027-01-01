// SPDX-License-Identifier: GPL-3.0-or-later
//! What the page and TermOS say to each other: JSON texts, and pictures as
//! bytes. The page is TermOS's own, but what comes from it is not trusted:
//! whoever has the cookie can send anything.

use std::collections::HashMap;
use std::time::Instant;

use serde::Deserialize;
use serde_json::{Value, json};
use termos_core::agents::{Answer, Asks, Row, State};
use termos_core::input::{KeyCode, KeyEvent, Mods, MouseButton, MouseEvent, MouseKind};
use termos_core::proto::{ClientMsg, FrameUpdate};
use termos_render::cell::{Cell, Style};
use termos_render::color::{Color, Rgb};
use termos_render::encode::CursorShape;

/// The longest message a page may send: a paste.
pub const LONGEST: usize = 1024 * 1024;
/// The longest from a page that may not type.
pub const LONGEST_OTHERS: usize = 4 * 1024;
const COLS: std::ops::RangeInclusive<u16> = 10..=500;
const ROWS: std::ops::RangeInclusive<u16> = 4..=300;
/// Styles remembered for one page before it starts over.
const MAX_STYLES: usize = 4096;

/// From the page.
#[derive(Clone, PartialEq, Deserialize)]
#[serde(tag = "t", rename_all = "kebab-case", deny_unknown_fields)]
pub enum FromPage {
    /// The first message of a page opened with a link.
    Link {
        token: String,
    },
    /// What the page can show. The first message, or the one after `link`.
    Hello {
        cols: u16,
        rows: u16,
        /// A cell, in pixels.
        cell: (u16, u16),
        /// The page's background.
        bg: u32,
        #[serde(default)]
        calm: bool,
        /// What the page of a device keeps (`auth::Pair`).
        #[serde(default)]
        key: Option<String>,
    },
    Key {
        k: String,
        #[serde(default)]
        m: u8,
    },
    Mouse {
        k: String,
        x: u16,
        y: u16,
        #[serde(default)]
        m: u8,
    },
    Paste {
        text: String,
    },
    Resize {
        cols: u16,
        rows: u16,
    },
    Focus {
        on: bool,
    },
    /// The last frame is on the screen.
    Shown,
    /// The user's answer to this question.
    Answer {
        q: u64,
        a: String,
    },
}

impl std::fmt::Debug for FromPage {
    // Secrets and what the user types are in it (D-017).
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FromPage(..)")
    }
}

/// Parses one text of the page.
pub fn from_page(text: &str) -> Option<FromPage> {
    if text.len() > LONGEST {
        return None;
    }
    serde_json::from_str(text).ok()
}

/// A size a page can ask for, within reason.
pub fn size(cols: u16, rows: u16) -> (u16, u16) {
    (
        cols.clamp(*COLS.start(), *COLS.end()),
        rows.clamp(*ROWS.start(), *ROWS.end()),
    )
}

pub fn color(rgb: u32) -> Rgb {
    let [_, r, g, b] = rgb.to_be_bytes();
    Rgb::new(r, g, b)
}

fn key(name: &str, mods: u8) -> Option<KeyEvent> {
    let code = match name {
        "Enter" => KeyCode::Enter,
        "Tab" => KeyCode::Tab,
        "Backspace" => KeyCode::Backspace,
        "Escape" => KeyCode::Esc,
        "ArrowLeft" => KeyCode::Left,
        "ArrowRight" => KeyCode::Right,
        "ArrowUp" => KeyCode::Up,
        "ArrowDown" => KeyCode::Down,
        "Home" => KeyCode::Home,
        "End" => KeyCode::End,
        "PageUp" => KeyCode::PageUp,
        "PageDown" => KeyCode::PageDown,
        "Insert" => KeyCode::Insert,
        "Delete" => KeyCode::Delete,
        _ => {
            let mut chars = name.chars();
            match (chars.next()?, chars.as_str()) {
                (c, "") if !c.is_control() => KeyCode::Char(c),
                ('F', n) => KeyCode::F(n.parse().ok().filter(|n| (1..=24).contains(n))?),
                _ => return None,
            }
        }
    };
    Some(KeyEvent::new(code, Mods::from_bits_truncate(mods)))
}

fn mouse(kind: &str) -> Option<MouseKind> {
    let (what, button) = kind.split_once('-').unwrap_or((kind, ""));
    let button = match button {
        "left" => Some(MouseButton::Left),
        "middle" => Some(MouseButton::Middle),
        "right" => Some(MouseButton::Right),
        _ => None,
    };
    Some(match (what, button) {
        ("down", Some(b)) => MouseKind::Down(b),
        ("up", Some(b)) => MouseKind::Up(b),
        ("drag", Some(b)) => MouseKind::Drag(b),
        ("move", None) => MouseKind::Moved,
        ("wheelup", None) => MouseKind::ScrollUp,
        ("wheeldown", None) => MouseKind::ScrollDown,
        ("wheelleft", None) => MouseKind::ScrollLeft,
        ("wheelright", None) => MouseKind::ScrollRight,
        _ => return None,
    })
}

/// What the page's input means to the desktop; `None`: nothing.
pub fn input(msg: &FromPage) -> Option<ClientMsg> {
    Some(match msg {
        FromPage::Key { k, m } => ClientMsg::Key(key(k, *m)?),
        FromPage::Mouse { k, x, y, m } => ClientMsg::Mouse(MouseEvent {
            kind: mouse(k)?,
            x: *x,
            y: *y,
            mods: Mods::from_bits_truncate(*m),
        }),
        FromPage::Paste { text } => ClientMsg::Paste(text.clone()),
        FromPage::Resize { cols, rows } => {
            let (cols, rows) = size(*cols, *rows);
            ClientMsg::Resize { cols, rows }
        }
        FromPage::Focus { on } => ClientMsg::Focus(*on),
        FromPage::Link { .. }
        | FromPage::Hello { .. }
        | FromPage::Shown
        | FromPage::Answer { .. } => return None,
    })
}

pub fn answer(word: &str) -> Option<Answer> {
    Some(match word {
        "allow" => Answer::Allow,
        "always" => Answer::Always,
        "deny" => Answer::Deny,
        _ => return None,
    })
}

/// A colour as a number: -1 the page's own, up to 255 the palette's, and from
/// 2^24 on the colour itself.
fn number(c: Color) -> i64 {
    match c {
        Color::Default => -1,
        Color::Indexed(i) => i64::from(i),
        Color::Rgb(Rgb { r, g, b }) => i64::from(u32::from_be_bytes([1, r, g, b])),
    }
}

/// Writes frames for one page. Each style goes there once and has a number
/// from then on.
#[derive(Debug, Default)]
pub struct Frames {
    styles: HashMap<(Style, u32), usize>,
}

impl Frames {
    fn style(&mut self, cell: &Cell, new: &mut Vec<Value>) -> usize {
        let next = self.styles.len();
        *self
            .styles
            .entry((cell.style, cell.link))
            .or_insert_with(|| {
                let s = cell.style;
                new.push(json!([
                    number(s.fg),
                    number(s.bg),
                    number(s.ul),
                    s.attrs.bits(),
                    cell.link
                ]));
                next
            })
    }

    /// One frame: `s` are the changed runs of cells, each `[row, column,
    /// style, text, style, text, …]`. A text with wide or joined letters is a
    /// list of `[letter, cells]`.
    pub fn frame(&mut self, f: &FrameUpdate) -> String {
        let over = self.styles.len() > MAX_STYLES;
        if over {
            self.styles.clear();
        }
        let mut new = Vec::new();
        let spans: Vec<Value> = f
            .spans
            .iter()
            .map(|span| {
                let mut out = vec![Value::from(span.row), Value::from(span.col)];
                let mut rest = &span.cells[..];
                while let Some(first) = rest.first() {
                    let same = |c: &&Cell| c.style == first.style && c.link == first.link;
                    let n = rest.iter().take_while(same).count();
                    let (run, tail) = rest.split_at(n);
                    rest = tail;
                    out.push(Value::from(self.style(first, &mut new)));
                    out.push(letters(run));
                }
                Value::Array(out)
            })
            .collect();
        let mut v = json!({ "t": "frame", "c": f.cols, "r": f.rows, "s": spans });
        if f.clear {
            v["clear"] = Value::from(true);
        }
        if over {
            v["restyle"] = Value::from(true);
        }
        if !new.is_empty() {
            v["y"] = Value::Array(new);
        }
        if let Some(c) = f.cursor {
            let shape = match c.shape {
                CursorShape::Block => "block",
                CursorShape::Underline => "underline",
                CursorShape::Bar => "bar",
            };
            v["u"] = json!([c.x, c.y, shape]);
        }
        if let Some(images) = &f.images {
            let all = images.iter().map(|i| {
                let [sx, sy, sw, sh] = i.src;
                json!([i.image, i.x, i.y, i.cols, i.rows, sx, sy, sw, sh])
            });
            v["i"] = Value::Array(all.collect());
        }
        if let Some(links) = &f.links {
            v["l"] = json!(links);
        }
        v.to_string()
    }
}

fn letters(run: &[Cell]) -> Value {
    let simple = |c: &Cell| c.width == 1 && c.display_symbol().chars().count() == 1;
    if run.iter().all(simple) {
        return Value::from(run.iter().map(Cell::display_symbol).collect::<String>());
    }
    let cells = run.iter().filter(|c| !c.is_continuation());
    Value::Array(
        cells
            .map(|c| json!([c.display_symbol(), c.width]))
            .collect(),
    )
}

/// A part of picture `id`: its number, whether it is the last one, its bytes.
pub fn picture(id: u32, last: bool, chunk: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + chunk.len());
    out.extend_from_slice(&id.to_le_bytes());
    out.push(u8::from(last));
    out.extend_from_slice(chunk);
    out
}

/// The agents, for a device that may answer them.
pub fn agents(rows: &[Row], now: Instant) -> String {
    let all = rows.iter().map(|r| {
        let mut v = json!({
            "k": r.key.get(),
            "kind": r.kind.word(),
            "name": r.name(),
            "state": state(r.state),
            "secs": now.saturating_duration_since(r.since).as_secs(),
            "title": r.title(),
            "behind": r.behind,
        });
        if let Some(p) = &r.place {
            v["session"] = Value::from(p.session.as_str());
        }
        if let Some(f) = r.folder.as_ref().and_then(|f| f.file_name()) {
            v["folder"] = Value::from(f.to_string_lossy());
        }
        if let Some(n) = &r.note {
            v["note"] = Value::from(n.text());
        }
        if let State::Working { progress: Some(p) } = r.state {
            v["progress"] = Value::from(p);
        }
        if let Some(q) = &r.question {
            v["q"] = json!({
                "id": q.id().get(),
                "kind": q.kind().word(),
                "text": q.text(),
                "more": q.more(),
                "can": q.can_answer(),
                "always": q.kind() == Asks::Address,
                "cut": q.cut(),
                "left": q.until().map(|u| u.saturating_duration_since(now).as_secs()),
            });
        }
        v
    });
    json!({ "t": "agents", "rows": all.collect::<Vec<_>>() }).to_string()
}

fn state(s: State) -> &'static str {
    match s {
        State::Finished { seen: false } => "done",
        s => s.word(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use termos_render::cell::Attrs;
    use termos_render::diff::Span;

    #[test]
    fn keys_and_clicks_mean_what_they_say() {
        let msg = |t: &str| input(&from_page(t).expect("parses"));
        assert_eq!(
            msg(r#"{"t":"key","k":"C","m":2}"#),
            Some(ClientMsg::Key(KeyEvent::ctrl('c')))
        );
        assert_eq!(
            msg(r#"{"t":"key","k":"F12"}"#),
            Some(ClientMsg::Key(KeyEvent::plain(KeyCode::F(12))))
        );
        assert_eq!(
            msg(r#"{"t":"key","k":"ü"}"#),
            Some(ClientMsg::Key(KeyEvent::ch('ü')))
        );
        for nothing in ["Shift", "F99", "", "\\u0003", "ab"] {
            assert_eq!(msg(&format!(r#"{{"t":"key","k":"{nothing}"}}"#)), None);
        }
        assert!(matches!(
            msg(r#"{"t":"mouse","k":"down-left","x":3,"y":4}"#),
            Some(ClientMsg::Mouse(MouseEvent {
                kind: MouseKind::Down(MouseButton::Left),
                x: 3,
                y: 4,
                ..
            }))
        ));
        assert_eq!(msg(r#"{"t":"mouse","k":"down","x":3,"y":4}"#), None);
        assert_eq!(
            msg(r#"{"t":"resize","cols":60000,"rows":0}"#),
            Some(ClientMsg::Resize { cols: 500, rows: 4 })
        );
        for bad in ["", "{}", "[]", r#"{"t":"command","c":"x"}"#, "null"] {
            assert_eq!(from_page(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_style_is_sent_once() {
        let red = Style::new().fg(Color::Indexed(1)).attrs(Attrs::BOLD);
        let wide = Cell {
            symbol: "漢".into(),
            width: 2,
            style: red,
            link: 0,
        };
        let cells = vec![
            Cell::new('a', Style::new()),
            Cell::new('b', Style::new()),
            wide,
            Cell::continuation(red),
            Cell::new('c', Style::new().bg(Color::rgb(1, 2, 3))),
        ];
        let f = FrameUpdate {
            cols: 10,
            rows: 2,
            clear: true,
            spans: vec![Span {
                row: 1,
                col: 0,
                cells,
            }],
            cursor: None,
            images: None,
            links: None,
        };
        let mut w = Frames::default();
        let first: Value = serde_json::from_str(&w.frame(&f)).expect("json");
        assert_eq!(first["s"], json!([[1, 0, 0, "ab", 1, [["漢", 2]], 2, "c"]]));
        assert_eq!(
            first["y"],
            json!([
                [-1, -1, -1, 0, 0],
                [1, -1, -1, 1, 0],
                [-1, 0x0101_0203, -1, 0, 0]
            ])
        );
        let second: Value = serde_json::from_str(&w.frame(&f)).expect("json");
        assert_eq!(second["s"], first["s"]);
        assert!(second.get("y").is_none());
    }
}
