// SPDX-License-Identifier: GPL-3.0-or-later
//! VT emulation behind the [`VtBackend`] trait (DECISIONS.md D-008), backed
//! by `alacritty_terminal`.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::{Cell as VtCell, Flags};
use alacritty_terminal::term::{Config as TermConfig, Term, TermMode};
use alacritty_terminal::vte::ansi::{
    Color as VtColor, CursorShape as VtShape, NamedColor, Processor, Rgb as VtRgb,
};
use termos_render::cell::{Attrs, Cell, Style};
use termos_render::color::Color;
use termos_render::encode::{CursorShape, CursorState};
use termos_render::grid::{Grid, Rect};

/// Something the emulated program asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VtEvent {
    Title(String),
    ResetTitle,
    Bell,
    /// Bytes to send back to the program (replies to queries such as DA or
    /// cursor-position reports).
    Reply(Vec<u8>),
    /// OSC 52: put text on the clipboard.
    Clipboard(String),
    /// OSC 7: the program's working directory changed.
    Cwd(PathBuf),
    /// The same from a shell on another machine (over SSH): its name, and
    /// the folder there.
    RemoteCwd(String, PathBuf),
    /// OSC 9, 99 or 777: the program asks for the user (D-116).
    Notify(crate::signals::Notice),
    /// A command the shell marked finished (OSC 133 `D` after `C`),
    /// with how long it ran (D-118).
    Finished(crate::blocks::Finished),
    /// The shell shows its prompt (OSC 133 `A`).
    Prompt,
    /// OSC 7501: what the program says it is doing.
    Status(crate::program_status::Message),
    /// The program asks whether that is read here (`bel`: how the question
    /// ended). Who reads it answers with [`crate::program_status::answer`],
    /// in the order of the other replies: a program that sees the one to DA1
    /// first takes this as unsupported.
    AsksStatus {
        bel: bool,
    },
    /// The terminal was reset (`ESC c`): nothing said before stands.
    Reset,
}

/// Terminal modes the desktop needs for routing input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VtModes {
    /// Any mouse reporting mode (1000/1002/1003) is on.
    pub mouse_report: bool,
    /// Report drags (1002) — implied by `mouse_motion`.
    pub mouse_drag: bool,
    /// Report all motion (1003).
    pub mouse_motion: bool,
    /// SGR mouse encoding (1006).
    pub sgr_mouse: bool,
    pub app_cursor: bool,
    pub bracketed_paste: bool,
    pub focus_events: bool,
    pub alt_screen: bool,
    /// Wheel becomes arrow keys on the alternate screen (1007).
    pub alternate_scroll: bool,
    /// Kitty keyboard protocol flags the program enabled (`CSI > flags
    /// u`), limited to [`KITTY_FLAGS_SUPPORTED`].
    pub kitty_flags: u8,
}

/// Kitty keyboard flags TermOS implements for programs in panes (all
/// five): disambiguate (1), event types (2), alternate keys (4), all keys
/// as escape codes (8), associated text (16). Repeats, releases and
/// alternate keys reach a program when the outer terminal reports them
/// (D-103); modifier keys pressed alone are not passed on.
pub const KITTY_FLAGS_SUPPORTED: u8 = 1 | 2 | 4 | 8 | 16;

/// The URI scheme of the hidden links that anchor images to text.
const ANCHOR: &str = "termos-image:";

/// A terminal emulator for one pane.
pub trait VtBackend: Send {
    /// Feeds program output.
    fn advance(&mut self, bytes: &[u8]);
    fn resize(&mut self, cols: u16, rows: u16);
    fn size(&self) -> (u16, u16);
    /// Events produced since the last call.
    fn take_events(&mut self) -> Vec<VtEvent>;
    fn modes(&self) -> VtModes;
    /// Cursor relative to the pane, if visible in the current view.
    fn cursor(&self) -> Option<CursorState>;
    /// Draws the visible screen (respecting scrollback position) at `at`.
    fn render_into(&self, grid: &mut Grid, at: Rect);
    /// Scrolls the view by `lines` (positive = back into history).
    fn scroll(&mut self, lines: i32);
    fn scroll_to_bottom(&mut self);
    /// Lines the view is scrolled back.
    fn display_offset(&self) -> usize;
    /// Lines of history above the screen.
    fn history_size(&self) -> usize;
    /// Text of a line: 0 is the top of the screen, negative is history.
    fn line_text(&self, line: i32) -> String;
    /// The history and the screen as the program wrote them: rows the
    /// terminal wrapped are joined back into one line.
    fn logical_lines(&self) -> Vec<String> {
        let history = i32::try_from(self.history_size()).unwrap_or(i32::MAX);
        let rows = i32::from(self.size().1);
        (-history..rows).map(|l| self.line_text(l)).collect()
    }
    /// [`VtBackend::logical_lines`], each with the line (0: top of the
    /// screen, negative: history) its first row is on (D-118).
    fn logical_lines_at(&self) -> Vec<(i32, String)> {
        let history = i32::try_from(self.history_size()).unwrap_or(i32::MAX);
        let rows = i32::from(self.size().1);
        (-history..rows).map(|l| (l, self.line_text(l))).collect()
    }
    /// Whether the shell marked a command as running (OSC 133); `None`
    /// when it has marked nothing, so there is no telling (D-118).
    fn command_running(&self) -> Option<bool> {
        None
    }
    /// How the first command from block `from` on stands, or without it the
    /// last one (OSC 133).
    fn command(&self, _from: Option<u64>) -> Option<crate::blocks::Command> {
        None
    }
    /// The block that what is typed now belongs to; `None` when the shell
    /// marks nothing.
    fn typed_into(&self) -> Option<u64> {
        None
    }
    /// Whether to keep what is printed for [`VtBackend::take_printed`], and
    /// whether all of it: else, where the shell marks its commands, without
    /// prompts and command lines.
    fn collect(&mut self, _on: bool, _all: bool) {}
    /// What was printed since the last call, as it came.
    fn take_printed(&mut self) -> Vec<u8> {
        Vec::new()
    }
    /// The lines on the screen that commands from block `from` on printed
    /// (`None`: all of them), wherever the view is.
    fn printed_on_screen(&self, _from: Option<u64>) -> Vec<String> {
        Vec::new()
    }
    /// The line the cursor is in, also while it is hidden: its end, when it
    /// goes over many rows.
    fn cursor_line(&self) -> String {
        String::new()
    }
    /// When a synchronized update (DEC 2026) started by the program must be
    /// flushed even if it never ends it.
    fn sync_deadline(&self) -> Option<Instant>;
    fn flush_sync(&mut self);
    /// The colours the pane's "default" foreground and background show as
    /// (the outer terminal's), for answering OSC 10/11 queries the program
    /// did not override.
    fn set_default_colors(&mut self, fg: termos_render::color::Rgb, bg: termos_render::color::Rgb);
    /// The size of a cell in pixels on the outer terminal, for images and
    /// for programs that ask (`CSI 14 t`, `CSI 16 t`).
    fn set_cell_px(&mut self, px: Option<termos_render::caps::PxSize>);
    /// Images programs placed that are (at least partly) in view.
    fn images(&self) -> Vec<crate::graphics::PaneImage>;
    /// The command blocks the shell marked (OSC 133) that are still in
    /// the history or on screen, oldest first.
    fn blocks(&self) -> Vec<crate::blocks::Block> {
        Vec::new()
    }
    /// The rows in view, as cells, with the links programs printed on
    /// them (M13a, D-118).
    fn view_rows(&self) -> Vec<crate::links::ViewRow> {
        (0..self.size().1)
            .map(|y| {
                let line = i32::from(y) - i32::try_from(self.display_offset()).unwrap_or(0);
                crate::links::ViewRow::plain(&self.line_text(line))
            })
            .collect()
    }
    /// The link a program printed (OSC 8) at a cell in view, if its
    /// scheme is one TermOS opens.
    fn link_at(&self, _x: u16, _y: u16) -> Option<String> {
        None
    }
}

#[derive(Clone, Default)]
struct Listener {
    events: Arc<Mutex<Vec<Event>>>,
}

impl EventListener for Listener {
    fn send_event(&self, event: Event) {
        if let Ok(mut q) = self.events.lock() {
            q.push(event);
        }
    }
}

/// The emulator is never narrower than this. `alacritty_terminal` cannot
/// reflow a double-width character into a single column: memory grows
/// without bound (found by the `vt_advance` fuzz target). A pane drawn one
/// cell wide simply shows the first column of a two-column screen.
pub const MIN_COLS: u16 = 2;

/// [`VtBackend`] over `alacritty_terminal`.
pub struct AlacrittyVt {
    term: Term<Listener>,
    parser: Processor,
    listener: Listener,
    pending: Vec<VtEvent>,
    cols: u16,
    rows: u16,
    scrollback: usize,
    intercept: crate::intercept::Interceptor,
    images: crate::graphics::PaneImages,
    cell_px: Option<termos_render::caps::PxSize>,
    guard: crate::kbguard::KeyboardStackGuard,
    /// Output after the guard, reused between calls.
    filtered: Vec<u8>,
    /// Default foreground and background (see
    /// [`VtBackend::set_default_colors`]).
    defaults: (VtRgb, VtRgb),
    /// Command blocks (OSC 133).
    blocks: crate::blocks::Tracker,
    /// kitty notifications (OSC 99) being assembled.
    notices: crate::signals::KittyNotices,
    /// What was printed, while somebody collects it, and whether prompts and
    /// command lines are wanted too.
    printed: Option<Vec<u8>>,
    prints_all: bool,
}

impl std::fmt::Debug for AlacrittyVt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AlacrittyVt")
            .field("cols", &self.cols)
            .field("rows", &self.rows)
            .finish_non_exhaustive()
    }
}

struct Size {
    cols: usize,
    rows: usize,
}

impl Dimensions for Size {
    fn total_lines(&self) -> usize {
        self.rows
    }
    fn screen_lines(&self) -> usize {
        self.rows
    }
    fn columns(&self) -> usize {
        self.cols
    }
}

impl AlacrittyVt {
    /// A row's text, untrimmed, and whether it wraps onto the next.
    fn row_text(&self, line: i32) -> (String, bool) {
        let row = &self.term.grid()[Line(line)];
        let mut s = String::new();
        for x in 0..usize::from(self.cols) {
            let c = &row[Column(x)];
            if c.flags
                .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
            {
                continue;
            }
            s.push(c.c);
            if let Some(extra) = c.zerowidth() {
                s.extend(extra.iter());
            }
        }
        let wraps = usize::from(self.cols)
            .checked_sub(1)
            .is_some_and(|last| row[Column(last)].flags.contains(Flags::WRAPLINE));
        (s, wraps)
    }

    pub fn new(cols: u16, rows: u16, scrollback: usize) -> Self {
        let (cols, rows) = (cols.max(MIN_COLS), rows.max(1));
        let listener = Listener::default();
        let config = term_config(scrollback);
        let size = Size {
            cols: usize::from(cols),
            rows: usize::from(rows),
        };
        Self {
            term: Term::new(config, &size, listener.clone()),
            parser: Processor::new(),
            listener,
            pending: Vec::new(),
            cols,
            rows,
            scrollback,
            intercept: crate::intercept::Interceptor::default(),
            images: crate::graphics::PaneImages::default(),
            cell_px: None,
            guard: crate::kbguard::KeyboardStackGuard::default(),
            filtered: Vec::new(),
            defaults: (default_rgb(256), default_rgb(257)),
            blocks: crate::blocks::Tracker::default(),
            notices: crate::signals::KittyNotices::default(),
            printed: None,
            prints_all: false,
        }
    }

    /// Replaces the emulator after it panicked (its state is unknown).
    fn reset_emulator(&mut self) {
        let size = Size {
            cols: usize::from(self.cols),
            rows: usize::from(self.rows),
        };
        self.term = Term::new(term_config(self.scrollback), &size, self.listener.clone());
        self.parser = Processor::new();
        self.guard = crate::kbguard::KeyboardStackGuard::default();
        self.pending.push(VtEvent::Reset);
    }

    fn drain_listener(&mut self) {
        let events = match self.listener.events.lock() {
            Ok(mut q) => std::mem::take(&mut *q),
            Err(_) => return,
        };
        for e in events {
            let mapped = match e {
                Event::Title(t) => Some(VtEvent::Title(t)),
                Event::ResetTitle => Some(VtEvent::ResetTitle),
                Event::Bell => Some(VtEvent::Bell),
                // Primary device attributes: a VT220 with Sixel (4) and
                // ANSI colour (22), instead of alacritty's bare VT102.
                Event::PtyWrite(s) if s == "\x1b[?6c" => {
                    Some(VtEvent::Reply(b"\x1b[?62;4;22c".to_vec()))
                }
                Event::PtyWrite(s) => Some(VtEvent::Reply(mask_keyboard_report(s.into_bytes()))),
                Event::ClipboardStore(_, text) => Some(VtEvent::Clipboard(text)),
                Event::ColorRequest(index, format) => {
                    let rgb = self.term.colors()[index].unwrap_or(match index {
                        // Foreground and cursor, background.
                        256 | 258 => self.defaults.0,
                        257 => self.defaults.1,
                        _ => default_rgb(index),
                    });
                    Some(VtEvent::Reply(format(rgb).into_bytes()))
                }
                Event::TextAreaSizeRequest(format) => {
                    let (cell_width, cell_height) = self.cell();
                    let size = alacritty_terminal::event::WindowSize {
                        num_lines: self.rows,
                        num_cols: self.cols,
                        cell_width,
                        cell_height,
                    };
                    Some(VtEvent::Reply(format(size).into_bytes()))
                }
                // Clipboard reads are refused (OSC 52 paste is a known
                // exfiltration vector); the rest has no meaning here.
                Event::ClipboardLoad(..)
                | Event::MouseCursorDirty
                | Event::CursorBlinkingChange
                | Event::Wakeup
                | Event::Exit
                | Event::ChildExit(_) => None,
            };
            if let Some(m) = mapped {
                self.pending.push(m);
            }
        }
    }
}

fn term_config(scrollback: usize) -> TermConfig {
    TermConfig {
        scrolling_history: scrollback,
        kitty_keyboard: true,
        ..TermConfig::default()
    }
}

/// The supported Kitty keyboard flags in `mode`.
fn kitty_flags(m: TermMode) -> u8 {
    let mut flags = 0;
    if m.contains(TermMode::DISAMBIGUATE_ESC_CODES) {
        flags |= 1;
    }
    if m.contains(TermMode::REPORT_EVENT_TYPES) {
        flags |= 2;
    }
    if m.contains(TermMode::REPORT_ALTERNATE_KEYS) {
        flags |= 4;
    }
    if m.contains(TermMode::REPORT_ALL_KEYS_AS_ESC) {
        flags |= 8;
    }
    if m.contains(TermMode::REPORT_ASSOCIATED_TEXT) {
        flags |= 16;
    }
    flags
}

/// The reply to `CSI ? u` lists only the flags we implement, so programs
/// know what they get.
fn mask_keyboard_report(reply: Vec<u8>) -> Vec<u8> {
    let Some(flags) = reply
        .strip_prefix(b"\x1b[?")
        .and_then(|r| r.strip_suffix(b"u"))
        .and_then(|n| std::str::from_utf8(n).ok())
        .and_then(|n| n.parse::<u16>().ok())
    else {
        return reply;
    };
    let masked = flags & u16::from(KITTY_FLAGS_SUPPORTED);
    format!("\x1b[?{masked}u").into_bytes()
}

/// Fallback colours for OSC 10/11/4 queries the program did not override.
fn default_rgb(index: usize) -> VtRgb {
    let rgb = match index {
        0..=255 => termos_render::color::xterm_256_to_rgb(u8::try_from(index).unwrap_or(0)),
        // Background
        257 => termos_render::color::Rgb::new(0, 0, 0),
        // Foreground, cursor and anything else
        _ => termos_render::color::Rgb::new(229, 229, 229),
    };
    VtRgb {
        r: rgb.r,
        g: rgb.g,
        b: rgb.b,
    }
}

/// Finds OSC 7 (`ESC ] 7 ; file://host/path` BEL|ST) in a chunk. Shells
/// emit the whole sequence in one write, so a sequence split across reads
/// is simply missed (the `/proc` fallback still applies on Linux). The
/// host's name and the folder there.
fn scan_osc7(bytes: &[u8]) -> Option<(String, PathBuf)> {
    let start = bytes.windows(4).rposition(|w| w == b"\x1b]7;")? + 4;
    let rest = &bytes[start..];
    let end = rest
        .iter()
        .position(|&b| b == 0x07 || b == 0x1b)
        .unwrap_or(rest.len());
    let uri = std::str::from_utf8(&rest[..end]).ok()?;
    let after_scheme = uri.strip_prefix("file://")?;
    let (host, path) = after_scheme.split_at(after_scheme.find('/')?);
    let path = percent_decode(path);
    // Any program's output can hold this, and the folder is shown and
    // handed on.
    let plain = |s: &str| !s.chars().any(char::is_control);
    (plain(host) && plain(&path)).then(|| (host.to_owned(), PathBuf::from(path)))
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

impl AlacrittyVt {
    fn map_color(&self, c: VtColor) -> Color {
        let override_at =
            |i: usize| self.term.colors()[i].map(|rgb| Color::rgb(rgb.r, rgb.g, rgb.b));
        match c {
            VtColor::Spec(rgb) => Color::rgb(rgb.r, rgb.g, rgb.b),
            VtColor::Indexed(i) => override_at(usize::from(i)).unwrap_or(Color::Indexed(i)),
            VtColor::Named(n) => {
                let idx = n as usize;
                if let Some(c) = override_at(idx) {
                    return c;
                }
                match n {
                    NamedColor::Foreground
                    | NamedColor::Background
                    | NamedColor::Cursor
                    | NamedColor::BrightForeground
                    | NamedColor::DimForeground => Color::Default,
                    NamedColor::DimBlack => Color::Indexed(0),
                    NamedColor::DimRed => Color::Indexed(1),
                    NamedColor::DimGreen => Color::Indexed(2),
                    NamedColor::DimYellow => Color::Indexed(3),
                    NamedColor::DimBlue => Color::Indexed(4),
                    NamedColor::DimMagenta => Color::Indexed(5),
                    NamedColor::DimCyan => Color::Indexed(6),
                    NamedColor::DimWhite => Color::Indexed(7),
                    _ => Color::Indexed(u8::try_from(idx).unwrap_or(7)),
                }
            }
        }
    }

    fn convert_cell(&self, c: &VtCell, links: &mut termos_render::link::LinkTable) -> Cell {
        let f = c.flags;
        let mut attrs = Attrs::empty();
        for (from, to) in [
            (Flags::BOLD, Attrs::BOLD),
            (Flags::DIM, Attrs::DIM),
            (Flags::ITALIC, Attrs::ITALIC),
            (Flags::UNDERLINE, Attrs::UNDERLINE),
            (Flags::DOUBLE_UNDERLINE, Attrs::DOUBLE_UNDERLINE),
            (Flags::UNDERCURL, Attrs::CURLY_UNDERLINE),
            (Flags::DOTTED_UNDERLINE, Attrs::DOTTED_UNDERLINE),
            (Flags::DASHED_UNDERLINE, Attrs::DASHED_UNDERLINE),
            (Flags::INVERSE, Attrs::REVERSE),
            (Flags::HIDDEN, Attrs::HIDDEN),
            (Flags::STRIKEOUT, Attrs::STRIKE),
        ] {
            if f.contains(from) {
                attrs |= to;
            }
        }
        let mut style = Style::new()
            .fg(self.map_color(c.fg))
            .bg(self.map_color(c.bg));
        style.attrs = attrs;
        if let Some(ul) = c.underline_color() {
            style.ul = self.map_color(ul);
        }
        let mut cell = Cell::new(c.c, style);
        if let Some(extra) = c.zerowidth() {
            for ch in extra {
                if !ch.is_control() {
                    cell.symbol.push(*ch);
                }
            }
        }
        if f.contains(Flags::WIDE_CHAR) {
            cell.width = 2;
        }
        // A program's link; TermOS's own anchors (`termos-image:`,
        // `termos-block:`) and unsafe schemes are not kept (D-118).
        if let Some(link) = c.hyperlink() {
            cell.link = links.intern(link.uri());
        }
        cell
    }

    /// The program's link at a cell of the view, if TermOS may open it.
    fn view_link(&self, x: u16, y: u16) -> Option<String> {
        if x >= self.cols || y >= self.rows {
            return None;
        }
        let g = self.term.grid();
        let offset = i32::try_from(g.display_offset()).unwrap_or(0);
        let row = &g[Line(i32::from(y) - offset)];
        let mut col = usize::from(x);
        if col > 0 && row[Column(col)].flags.contains(Flags::WIDE_CHAR_SPACER) {
            col -= 1;
        }
        let link = row[Column(col)].hyperlink()?;
        termos_render::link::allowed(link.uri()).then(|| link.uri().to_owned())
    }
}

impl VtBackend for AlacrittyVt {
    fn advance(&mut self, bytes: &[u8]) {
        if let Some((host, cwd)) = scan_osc7(bytes) {
            let here = crate::links::is_local_host(&host, crate::links::local_host().as_deref());
            self.pending.push(if here {
                VtEvent::Cwd(cwd)
            } else {
                VtEvent::RemoteCwd(host, cwd)
            });
        }
        let mut pieces = Vec::new();
        self.intercept.feed(bytes, &mut pieces);
        for piece in pieces {
            match piece {
                crate::intercept::Piece::Bytes(b) => self.output(&b),
                crate::intercept::Piece::Osc { number, body, bel } => {
                    self.osc(number, &body, bel);
                }
                crate::intercept::Piece::Reset => self.pending.push(VtEvent::Reset),
                crate::intercept::Piece::Kitty(body) => self.kitty(&body),
                crate::intercept::Piece::Sixel { data, .. } => self.sixel(&data),
                crate::intercept::Piece::CellSizeQuery => {
                    let (w, h) = self.cell();
                    self.reply(format!("\x1b[6;{h};{w}t"));
                }
                crate::intercept::Piece::GraphicsAttr { item, action } => {
                    self.graphics_attr(item, action);
                }
            }
        }
    }

    fn set_cell_px(&mut self, px: Option<termos_render::caps::PxSize>) {
        self.cell_px = px;
    }

    fn blocks(&self) -> Vec<crate::blocks::Block> {
        self.scan_blocks()
    }

    fn link_at(&self, x: u16, y: u16) -> Option<String> {
        self.view_link(x, y)
    }

    fn view_rows(&self) -> Vec<crate::links::ViewRow> {
        let g = self.term.grid();
        let offset = i32::try_from(g.display_offset()).unwrap_or(0);
        let cols = usize::from(self.cols);
        (0..self.rows)
            .map(|y| {
                let row = &g[Line(i32::from(y) - offset)];
                let mut out = crate::links::ViewRow::default();
                let mut open: Option<(u16, String)> = None;
                for x in 0..cols {
                    let c = &row[Column(x)];
                    let col = u16::try_from(x).unwrap_or(u16::MAX);
                    let link = c
                        .hyperlink()
                        .map(|l| l.uri().to_owned())
                        .filter(|u| termos_render::link::allowed(u));
                    if c.flags.contains(Flags::WIDE_CHAR_SPACER) {
                        continue;
                    }
                    if open.as_ref().map(|(_, u)| u) != link.as_ref() {
                        if let Some((x0, url)) = open.take() {
                            out.links.push((x0, col, url));
                        }
                        open = link.map(|u| (col, u));
                    }
                    if c.flags.contains(Flags::LEADING_WIDE_CHAR_SPACER) {
                        out.text.push(' ');
                        out.cells.push((col, 1));
                        continue;
                    }
                    let width = if c.flags.contains(Flags::WIDE_CHAR) {
                        2
                    } else {
                        1
                    };
                    out.text.push(c.c);
                    out.cells.push((col, width));
                    for extra in c.zerowidth().into_iter().flatten() {
                        out.text.push(*extra);
                        out.cells.push((col, 0));
                    }
                }
                if let Some((x0, url)) = open {
                    out.links.push((x0, self.cols, url));
                }
                out.wraps = cols
                    .checked_sub(1)
                    .is_some_and(|last| row[Column(last)].flags.contains(Flags::WRAPLINE));
                out
            })
            .collect()
    }

    fn images(&self) -> Vec<crate::graphics::PaneImage> {
        if self.images.is_empty() {
            return Vec::new();
        }
        let grid = self.term.grid();
        let offset = i32::try_from(grid.display_offset()).unwrap_or(0);
        let history = i32::try_from(grid.history_size()).unwrap_or(0);
        let above = i32::from(self.images.max_rows());
        let mut out = Vec::new();
        for view_y in -above..i32::from(self.rows) {
            let line = view_y - offset;
            if line < -history || line >= i32::from(self.rows) {
                continue;
            }
            let row = &grid[Line(line)];
            for x in 0..usize::from(self.cols) {
                let Some(link) = row[Column(x)].hyperlink() else {
                    continue;
                };
                let Some(anchor) = link
                    .uri()
                    .strip_prefix(ANCHOR)
                    .and_then(|n| n.parse::<u64>().ok())
                else {
                    continue;
                };
                if let Some(p) = self.images.placed(anchor)
                    && view_y + i32::from(p.rows) > 0
                {
                    out.push(crate::graphics::PaneImage {
                        key: p.key,
                        picture: std::sync::Arc::clone(&p.picture),
                        x: u16::try_from(x).unwrap_or(u16::MAX),
                        y: view_y,
                        cols: p.cols,
                        rows: p.rows,
                    });
                }
            }
        }
        out
    }

    fn resize(&mut self, cols: u16, rows: u16) {
        let (cols, rows) = (cols.max(MIN_COLS), rows.max(1));
        if (cols, rows) == (self.cols, self.rows) {
            return;
        }
        self.cols = cols;
        self.rows = rows;
        self.term.resize(Size {
            cols: usize::from(cols),
            rows: usize::from(rows),
        });
        self.drain_listener();
    }

    fn size(&self) -> (u16, u16) {
        (self.cols, self.rows)
    }

    fn take_events(&mut self) -> Vec<VtEvent> {
        self.drain_listener();
        std::mem::take(&mut self.pending)
    }

    fn modes(&self) -> VtModes {
        let m = *self.term.mode();
        VtModes {
            mouse_report: m.intersects(TermMode::MOUSE_MODE),
            mouse_drag: m.intersects(TermMode::MOUSE_DRAG | TermMode::MOUSE_MOTION),
            mouse_motion: m.contains(TermMode::MOUSE_MOTION),
            sgr_mouse: m.contains(TermMode::SGR_MOUSE),
            app_cursor: m.contains(TermMode::APP_CURSOR),
            bracketed_paste: m.contains(TermMode::BRACKETED_PASTE),
            focus_events: m.contains(TermMode::FOCUS_IN_OUT),
            alt_screen: m.contains(TermMode::ALT_SCREEN),
            alternate_scroll: m.contains(TermMode::ALTERNATE_SCROLL),
            kitty_flags: kitty_flags(m),
        }
    }

    fn cursor(&self) -> Option<CursorState> {
        if !self.term.mode().contains(TermMode::SHOW_CURSOR) {
            return None;
        }
        let grid = self.term.grid();
        let offset = i32::try_from(grid.display_offset()).ok()?;
        let point = grid.cursor.point;
        let y = point.line.0 + offset;
        if y < 0 || y >= i32::from(self.rows) {
            return None;
        }
        let style = self.term.cursor_style();
        let shape = match style.shape {
            VtShape::Hidden => return None,
            VtShape::Underline => CursorShape::Underline,
            VtShape::Beam => CursorShape::Bar,
            VtShape::Block | VtShape::HollowBlock => CursorShape::Block,
        };
        Some(CursorState {
            x: u16::try_from(point.column.0).ok()?,
            y: u16::try_from(y).ok()?,
            shape,
            blinking: style.blinking,
        })
    }

    fn render_into(&self, grid: &mut Grid, at: Rect) {
        let g = self.term.grid();
        let offset = i32::try_from(g.display_offset()).unwrap_or(0);
        let rows = at.h.min(self.rows);
        let cols = at.w.min(self.cols);
        for y in 0..rows {
            let line = Line(i32::from(y) - offset);
            let row = &g[line];
            for x in 0..cols {
                let c = &row[Column(usize::from(x))];
                if c.flags.contains(Flags::WIDE_CHAR_SPACER) {
                    continue;
                }
                let mut cell = if c.flags.contains(Flags::LEADING_WIDE_CHAR_SPACER) {
                    Cell::blank(Style::new().bg(self.map_color(c.bg)))
                } else {
                    self.convert_cell(c, grid.links_mut())
                };
                if cell.width == 2 && x + 1 >= cols {
                    // Clipped wide character.
                    cell = Cell::blank(cell.style);
                }
                grid.set(at.x + x, at.y + y, cell);
            }
        }
        if self.blocks.any_failed() {
            self.mark_failed(grid, at);
        }
    }

    fn scroll(&mut self, lines: i32) {
        self.term.scroll_display(Scroll::Delta(lines));
        self.drain_listener();
    }

    fn scroll_to_bottom(&mut self) {
        self.term.scroll_display(Scroll::Bottom);
        self.drain_listener();
    }

    fn display_offset(&self) -> usize {
        self.term.grid().display_offset()
    }

    fn history_size(&self) -> usize {
        self.term.history_size()
    }

    fn line_text(&self, line: i32) -> String {
        let history = i32::try_from(self.history_size()).unwrap_or(i32::MAX);
        if line < -history || line >= i32::from(self.rows) {
            return String::new();
        }
        self.row_text(line).0.trim_end().to_owned()
    }

    fn logical_lines(&self) -> Vec<String> {
        let history = i32::try_from(self.history_size()).unwrap_or(i32::MAX);
        let mut out = Vec::new();
        let mut current = String::new();
        for line in -history..i32::from(self.rows) {
            let (text, wraps) = self.row_text(line);
            if wraps {
                // Its trailing blanks are the line's own.
                current.push_str(&text);
            } else {
                current.push_str(text.trim_end());
                out.push(std::mem::take(&mut current));
            }
        }
        if !current.is_empty() {
            out.push(current);
        }
        out
    }

    fn logical_lines_at(&self) -> Vec<(i32, String)> {
        let history = i32::try_from(self.history_size()).unwrap_or(i32::MAX);
        let mut out = Vec::new();
        let mut current = String::new();
        let mut start: Option<i32> = None;
        for line in -history..i32::from(self.rows) {
            let (text, wraps) = self.row_text(line);
            let first = *start.get_or_insert(line);
            if wraps {
                current.push_str(&text);
            } else {
                current.push_str(text.trim_end());
                out.push((first, std::mem::take(&mut current)));
                start = None;
            }
        }
        if let Some(first) = start
            && !current.is_empty()
        {
            out.push((first, current));
        }
        out
    }

    fn command_running(&self) -> Option<bool> {
        self.blocks
            .marked()
            .then(|| self.blocks.phase() == crate::blocks::Phase::Output)
    }

    fn command(&self, from: Option<u64>) -> Option<crate::blocks::Command> {
        self.blocks.command(from)
    }

    fn typed_into(&self) -> Option<u64> {
        self.blocks.typed_into()
    }

    fn collect(&mut self, on: bool, all: bool) {
        self.printed = on.then(|| self.printed.take().unwrap_or_default());
        self.prints_all = all;
    }

    fn take_printed(&mut self) -> Vec<u8> {
        self.printed
            .as_mut()
            .map(std::mem::take)
            .unwrap_or_default()
    }

    fn printed_on_screen(&self, from: Option<u64>) -> Vec<String> {
        self.scan_printed(from)
    }

    fn cursor_line(&self) -> String {
        /// A question is not longer; a line without an end can fill the
        /// whole history.
        const ROWS: i32 = 8;
        let g = self.term.grid();
        let top = -i32::try_from(g.history_size()).unwrap_or(0);
        let last = g.cursor.point.line.0;
        let top = top.max(last - ROWS + 1);
        let mut line = last;
        let mut text = self.row_text(line).0;
        while line > top && self.row_text(line - 1).1 {
            line -= 1;
            text.insert_str(0, &self.row_text(line).0);
        }
        text.trim_end().to_owned()
    }

    fn sync_deadline(&self) -> Option<Instant> {
        self.parser.sync_timeout().sync_timeout()
    }

    fn flush_sync(&mut self) {
        self.parser.stop_sync(&mut self.term);
        self.drain_listener();
    }

    fn set_default_colors(&mut self, fg: termos_render::color::Rgb, bg: termos_render::color::Rgb) {
        let vt = |c: termos_render::color::Rgb| VtRgb {
            r: c.r,
            g: c.g,
            b: c.b,
        };
        self.defaults = (vt(fg), vt(bg));
    }
}

/// How the cursor moves after an image, as the terminals that show them
/// do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum After {
    /// Sixel (with sixel scrolling): to the line below the image, in the
    /// image's first column.
    Below,
    /// Kitty: right of the image, on its last row.
    Right,
    /// Kitty with `C=1`: where it was.
    Stay,
}

impl AlacrittyVt {
    /// Feeds bytes to the emulator through the keyboard-stack guard,
    /// surviving an emulator panic, and collects its replies so they stay
    /// in order with ours.
    fn parse(&mut self, bytes: &[u8]) {
        let mut filtered = std::mem::take(&mut self.filtered);

        filtered.clear();
        self.guard.filter(bytes, &mut filtered);
        let (parser, term) = (&mut self.parser, &mut self.term);
        let parsed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            parser.advance(term, &filtered);
        }));
        self.filtered = filtered;
        if parsed.is_err() {
            // A bug in the emulator must not take the server and every
            // other session down: start this pane's terminal afresh.
            tracing::error!("the terminal emulator panicked on program output; resetting the pane");
            self.reset_emulator();
        }
        self.drain_listener();
    }

    /// Program output: while a command line is being typed, its end (the
    /// line it ends on) starts the command's output (D-116).
    fn output(&mut self, mut bytes: &[u8]) {
        while self.blocks.phase() == crate::blocks::Phase::Input
            && let Some(i) = bytes.iter().position(|b| *b == b'\n')
        {
            self.parse(&bytes[..=i]);
            if let Some(close) = self.output_start(false) {
                self.parse(&close);
            }
            bytes = &bytes[i + 1..];
        }
        if !bytes.is_empty() {
            if self.prints()
                && let Some(printed) = &mut self.printed
            {
                printed.extend_from_slice(bytes);
            }
            self.parse(bytes);
        }
    }

    /// A notification, a shell mark or a status report.
    fn osc(&mut self, number: u16, body: &[u8], bel: bool) {
        use crate::program_status::{self, Message};
        use crate::signals::{Mark, Signal};
        if number == program_status::NUMBER {
            match program_status::parse(body) {
                Some(Message::Query) => self.pending.push(VtEvent::AsksStatus { bel }),
                Some(m) => self.pending.push(VtEvent::Status(m)),
                None => {}
            }
            return;
        }
        if number == 99 {
            if let Some(n) = self.notices.feed(body) {
                self.pending.push(VtEvent::Notify(n));
            }
            return;
        }
        match crate::signals::parse(number, body) {
            Some(Signal::Notify(n)) => self.pending.push(VtEvent::Notify(n)),
            Some(Signal::Mark(m)) => {
                let prompt = m == Mark::PromptStart;
                // The command's last line ends with it.
                if matches!(m, Mark::PromptStart | Mark::Finished(_))
                    && self.prints()
                    && let Some(printed) = &mut self.printed
                {
                    printed.push(b'\n');
                }
                let feed = match m {
                    Mark::PromptStart => Some(self.blocks.prompt_start()),
                    Mark::InputStart => self.blocks.input_start(),
                    Mark::OutputStart => self.output_start(true),
                    Mark::Finished(exit) => self.blocks.finished(exit),
                    Mark::CommandLine(line) => {
                        self.blocks.command_line(line);
                        None
                    }
                };
                if let Some(bytes) = feed {
                    self.parse(&bytes);
                }
                for f in self.blocks.take_finished() {
                    self.pending.push(VtEvent::Finished(f));
                }
                if prompt {
                    self.pending.push(VtEvent::Prompt);
                }
            }
            None => {}
        }
    }

    /// The block and part a cell's hidden link names.
    /// The command line was sent: remembers it before it can scroll away or
    /// be cleared.
    fn output_start(&mut self, explicit: bool) -> Option<Vec<u8>> {
        if let Some(id) = self.blocks.typing()
            && let Some(line) = self.typed_line(id)
        {
            self.blocks.typed(id, line);
        }
        self.blocks.output_start(explicit)
    }

    /// The command line of block `id`, which ends at the cursor or just
    /// above it.
    fn typed_line(&self, id: u64) -> Option<String> {
        let g = self.term.grid();
        let top = -i32::try_from(g.history_size()).unwrap_or(0);
        let mut rows: Vec<(String, bool)> = Vec::new();
        for line in (top..=g.cursor.point.line.0).rev() {
            let row = &g[Line(line)];
            let mut text = String::new();
            let mut its = false;
            for x in 0..usize::from(self.cols) {
                let c = &row[Column(x)];
                let Some((_, part)) = Self::block_of(c).filter(|(b, _)| *b == id) else {
                    continue;
                };
                its = true;
                if part == crate::blocks::Part::Command
                    && !c
                        .flags
                        .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                {
                    text.push(c.c);
                }
            }
            if its {
                rows.push((text, self.row_text(line).1));
            } else if !rows.is_empty() || line + 2 < g.cursor.point.line.0 {
                break;
            }
        }
        let mut out = String::new();
        for (text, wraps) in rows.iter().rev() {
            out.push_str(text);
            if !wraps {
                out.push('\n');
            }
        }
        Some(out.trim().to_owned()).filter(|l| !l.is_empty())
    }

    fn block_of(c: &VtCell) -> Option<(u64, crate::blocks::Part)> {
        c.hyperlink().and_then(|l| crate::blocks::anchor(l.uri()))
    }

    /// Whether what comes now is collected: a program's output, as far as
    /// the shell says it.
    fn prints(&self) -> bool {
        self.prints_all
            || !self.blocks.marked()
            || self.blocks.phase() == crate::blocks::Phase::Output
    }

    /// The text on the screen that is of no prompt or command line, from
    /// where block `from` begins. When not even the prompt of an older one is
    /// there, it all came later.
    fn scan_printed(&self, from: Option<u64>) -> Vec<String> {
        let g = self.term.grid();
        let mut out = Vec::new();
        let mut current = String::new();
        let mut counts = true;
        let mut begun = false;
        for line in 0..i32::from(self.rows) {
            let row = &g[Line(line)];
            for x in 0..usize::from(self.cols) {
                let c = &row[Column(x)];
                if let Some((id, _)) = Self::block_of(c) {
                    counts = from.is_none_or(|f| id >= f);
                    // What stands above it is older.
                    if !counts || (from == Some(id) && !begun) {
                        begun = counts;
                        out.clear();
                        current.clear();
                    }
                    continue;
                }
                if !c
                    .flags
                    .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                {
                    current.push(c.c);
                    current.extend(c.zerowidth().into_iter().flatten());
                }
            }
            let wraps = self.row_text(line).1 && line + 1 < i32::from(self.rows);
            if !counts {
                current.clear();
            } else if !wraps {
                out.push(current.trim_end().to_owned());
                current.clear();
            }
        }
        out
    }

    /// Finds the blocks in the history and on screen.
    fn scan_blocks(&self) -> Vec<crate::blocks::Block> {
        use crate::blocks::{Block, BlockState, Part};
        struct Found {
            id: u64,
            /// Where its first marked cell is.
            start: (i32, usize),
            /// The last line holding its prompt or command.
            last: i32,
            /// The command as typed, row by row.
            typed: Vec<(i32, String)>,
        }
        let g = self.term.grid();
        let history = i32::try_from(g.history_size()).unwrap_or(0);
        let rows = i32::from(self.rows);
        let cols = usize::from(self.cols);
        let mut found: Vec<Found> = Vec::new();
        for line in -history..rows {
            let row = &g[Line(line)];
            for x in 0..cols {
                let c = &row[Column(x)];
                let Some((id, part)) = Self::block_of(c) else {
                    continue;
                };
                let at = match found.iter().rposition(|f| f.id == id) {
                    Some(at) => at,
                    None => {
                        found.push(Found {
                            id,
                            start: (line, x),
                            last: line,
                            typed: Vec::new(),
                        });
                        found.len() - 1
                    }
                };
                let f = &mut found[at];
                f.last = line;
                if part == Part::Command
                    && !c
                        .flags
                        .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                {
                    match f.typed.last_mut() {
                        Some((l, text)) if *l == line => text.push(c.c),
                        _ => f.typed.push((line, c.c.to_string())),
                    }
                }
            }
        }
        // One whose prompt is gone (its output is longer than the history,
        // or it cleared the screen) is found by what follows it.
        let mut lost: Vec<(usize, Found)> = Vec::new();
        for (i, f) in found.iter().enumerate() {
            let before = i.checked_sub(1).map(|b| &found[b]);
            // The last that ran a command; empty lines can follow it.
            let id = (before.map_or(0, |b| b.id + 1)..f.id)
                .rev()
                .map_while(|id| Some((id, self.blocks.info(id)?)))
                .find(|(_, i)| i.ran && i.finished)
                .map(|(id, _)| id);
            if let Some(id) = id {
                let top = before.map_or(-history, |b| (b.last + 1).max(0));
                let start = (top.min(f.start.0), 0);
                lost.push((
                    i,
                    Found {
                        id,
                        start,
                        last: start.0 - 1,
                        typed: Vec::new(),
                    },
                ));
            }
        }
        let cut: Vec<u64> = lost.iter().map(|(_, f)| f.id).collect();
        for (i, f) in lost.into_iter().rev() {
            found.insert(i, f);
        }
        // The rows' text, and whether each wraps onto the next.
        let text = |line: i32| self.row_text(line);
        let cursor_line = g.cursor.point.line.0;
        let mut out = Vec::with_capacity(found.len());
        for (i, f) in found.iter().enumerate() {
            let info = self.blocks.info(f.id);
            // Its output: from the line after its command to where the
            // next block starts (or the cursor).
            let (end_line, end_x) = match found.get(i + 1) {
                Some(next) => next.start,
                None => (cursor_line.max(f.last), usize::MAX),
            };
            let mut output: Vec<String> = Vec::new();
            let mut first_row = None;
            let mut last_row = None;
            let mut joined = false;
            for line in f.last + 1..=end_line.min(rows - 1) {
                let (mut t, wraps) = text(line);
                if line == end_line {
                    t = t.chars().take(end_x).collect();
                }
                let t_trim = t.trim_end().to_owned();
                if joined {
                    if let Some(prev) = output.last_mut() {
                        prev.push_str(&t);
                    }
                } else {
                    output.push(t_trim.clone());
                }
                if joined && let Some(prev) = output.last_mut() {
                    let keep = prev.trim_end().len();
                    prev.truncate(keep);
                }
                joined = wraps && line != end_line;
                if !t_trim.is_empty() {
                    first_row.get_or_insert(line);
                    last_row = Some(line);
                }
            }
            while output.last().is_some_and(String::is_empty) {
                output.pop();
            }
            while output.first().is_some_and(String::is_empty) {
                output.remove(0);
            }
            let command = info.and_then(|i| i.command.clone()).unwrap_or_else(|| {
                let mut s = String::new();
                for (n, (line, t)) in f.typed.iter().enumerate() {
                    if n > 0 {
                        let prev_wraps = text(f.typed[n - 1].0).1 && *line == f.typed[n - 1].0 + 1;
                        if !prev_wraps {
                            s.push('\n');
                        }
                    }
                    s.push_str(t);
                }
                let on_screen = s.trim();
                match info.and_then(|i| i.typed.as_ref()) {
                    Some(typed) if on_screen.is_empty() => typed.clone(),
                    _ if on_screen.is_empty() && cut.contains(&f.id) => {
                        "(a command no longer on the screen)".to_owned()
                    }
                    _ => on_screen.to_owned(),
                }
            });
            let state = match info {
                Some(i) if i.finished => BlockState::Finished,
                _ if self.blocks.is_current(f.id)
                    && matches!(self.blocks.phase(), crate::blocks::Phase::Output) =>
                {
                    BlockState::Running
                }
                _ if self.blocks.is_current(f.id) => BlockState::Prompt,
                _ => BlockState::Finished,
            };
            out.push(Block {
                id: f.id,
                prompt_line: f.start.0,
                command,
                output,
                output_rows: first_row.zip(last_row),
                exit: info.and_then(|i| i.exit),
                state,
                cut: cut.contains(&f.id),
            });
        }
        out
    }

    /// Marks failed commands in view: their status at the right end of
    /// their command line, where it is blank.
    fn mark_failed(&self, grid: &mut Grid, at: Rect) {
        let g = self.term.grid();
        let offset = i32::try_from(g.display_offset()).unwrap_or(0);
        let rows = at.h.min(self.rows);
        let cols = at.w.min(self.cols);
        let mut marked: Vec<u64> = Vec::new();
        for y in 0..rows {
            let line = Line(i32::from(y) - offset);
            let row = &g[line];
            let mut hit = None;
            for x in 0..usize::from(cols) {
                if let Some((id, part)) = Self::block_of(&row[Column(x)]) {
                    hit = Some((id, part));
                    if part == crate::blocks::Part::Command {
                        break;
                    }
                }
            }
            let Some((id, _)) = hit else {
                continue;
            };
            let Some(code) = self
                .blocks
                .info(id)
                .and_then(|i| i.exit)
                .filter(|e| *e != 0)
            else {
                continue;
            };
            if marked.contains(&id) {
                continue;
            }
            marked.push(id);
            let label = format!(" \u{2717} {code}");
            let w = u16::try_from(label.chars().count()).unwrap_or(u16::MAX);
            if w + 1 >= cols {
                continue;
            }
            let start = cols - w;
            // Only over blank cells: never hide text.
            let blank = (start..cols).all(|x| {
                let c = &row[Column(usize::from(x))];
                c.c == ' ' && !c.flags.intersects(Flags::WIDE_CHAR_SPACER)
            });
            if !blank {
                continue;
            }
            let red = self.map_color(VtColor::Named(NamedColor::Red));
            let style = Style::new()
                .fg(red)
                .bg(self.map_color(VtColor::Named(NamedColor::Background)));
            grid.put_str(at.x + start, at.y + y, &label, style, at.x + cols);
        }
    }

    fn reply(&mut self, text: String) {
        self.pending.push(VtEvent::Reply(text.into_bytes()));
    }

    /// The cell size images and pixel reports use.
    fn cell(&self) -> (u16, u16) {
        let c = self
            .cell_px
            .unwrap_or(termos_render::graphics::DEFAULT_CELL);
        (
            u16::try_from(c.width).unwrap_or(10).max(1),
            u16::try_from(c.height).unwrap_or(20).max(1),
        )
    }

    /// XTSMGRAPHICS: colour registers (1) and the largest Sixel image (2).
    fn graphics_attr(&mut self, item: u32, action: u32) {
        let (cw, ch) = self.cell();
        let text = match (item, action) {
            (1, 1 | 4) => "\x1b[?1;0;256S".to_owned(),
            (2, 1 | 4) => format!(
                "\x1b[?2;0;{};{}S",
                u32::from(self.cols) * u32::from(cw),
                u32::from(self.rows) * u32::from(ch)
            ),
            _ => format!("\x1b[?{item};1;0S"),
        };
        self.reply(text);
    }

    /// A Sixel image at the cursor.
    fn sixel(&mut self, data: &[u8]) {
        let budget = (crate::graphics::MAX_PANE_BYTES / 4) as u64;
        match termos_render::graphics::sixel::decode(
            data,
            termos_render::graphics::MAX_SIDE,
            budget,
        ) {
            Ok(picture) => {
                let key = termos_core::app::new_image_key();
                self.place(std::sync::Arc::new(picture), key, None, After::Below);
            }
            Err(e) => tracing::debug!("a Sixel image was dropped: {e}"),
        }
    }

    /// A Kitty graphics command.
    fn kitty(&mut self, body: &[u8]) {
        use crate::graphics::{decode_kitty, parse_kitty};
        let (cmd, payload) = parse_kitty(body);
        // The next chunk of a transmission in progress.
        if let Some((first, mut data)) = self.images.pending.take() {
            data.extend_from_slice(payload);
            if data.len() > crate::intercept::MAX_SEQUENCE {
                self.kitty_reply(&first, Err("EFBIG:image too large".into()));
            } else if cmd.more {
                self.images.pending = Some((first, data));
            } else {
                self.kitty_transmitted(&first, &data);
            }
            return;
        }
        match cmd.action {
            b'q' => {
                let result = decode_kitty(&cmd, payload).map(|_| ());
                self.kitty_reply(&cmd, result);
            }
            b't' | b'T' if cmd.more => self.images.pending = Some((cmd, payload.to_vec())),
            b't' | b'T' => self.kitty_transmitted(&cmd, payload),
            b'p' => {
                let found = cmd.id.and_then(|id| self.images.transmitted(id));
                match found {
                    Some((pic, key)) => {
                        self.kitty_place(&cmd, pic, key);
                        self.kitty_reply(&cmd, Ok(()));
                    }
                    None => self.kitty_reply(&cmd, Err("ENOENT:no such image".into())),
                }
            }
            b'd' => {
                let what = if cmd.delete == 0 { b'a' } else { cmd.delete };
                self.images.delete(what, cmd.id);
            }
            _ => self.kitty_reply(&cmd, Err("EINVAL:unsupported action".into())),
        }
    }

    fn kitty_transmitted(&mut self, cmd: &crate::graphics::KittyCmd, data: &[u8]) {
        if cmd.unicode {
            self.kitty_reply(
                cmd,
                Err("EINVAL:unicode placeholders are not supported".into()),
            );
            return;
        }
        match crate::graphics::decode_kitty(cmd, data) {
            Ok(picture) => {
                let id = self.images.transmit(cmd.id, picture);
                if cmd.action == b'T'
                    && let Some((pic, key)) = self.images.transmitted(id)
                {
                    self.kitty_place(cmd, pic, key);
                }
                self.kitty_reply(cmd, Ok(()));
            }
            Err(e) => self.kitty_reply(cmd, Err(e)),
        }
    }

    /// Shows a transmitted image at the cursor (cropped and sized as asked).
    fn kitty_place(
        &mut self,
        cmd: &crate::graphics::KittyCmd,
        picture: std::sync::Arc<termos_render::graphics::Picture>,
        key: u64,
    ) {
        let [x, y, w, h] = cmd.src;
        let (picture, key) = if x == 0 && y == 0 && w == 0 && h == 0 {
            (picture, key)
        } else {
            let w = if w == 0 { picture.width() } else { w };
            let h = if h == 0 { picture.height() } else { h };
            (
                std::sync::Arc::new(picture.crop(x, y, w, h)),
                termos_core::app::new_image_key(),
            )
        };
        let size = (cmd.cols > 0 || cmd.rows > 0).then_some((cmd.cols, cmd.rows));
        let after = if cmd.stay { After::Stay } else { After::Right };
        self.place(picture, key, size, after);
    }

    fn kitty_reply(&mut self, cmd: &crate::graphics::KittyCmd, result: Result<(), String>) {
        // Kitty answers only commands that name an image, and `q` mutes
        // the answers (1: successes, 2: everything).
        let Some(id) = cmd
            .id
            .map(|i| format!("i={i}"))
            .or_else(|| cmd.number.map(|n| format!("I={n}")))
        else {
            return;
        };
        let text = match result {
            Ok(()) if cmd.quiet == 0 => "OK".to_owned(),
            Err(e) if cmd.quiet < 2 => e,
            _ => return,
        };
        self.reply(format!("\x1b_G{id};{text}\x1b\\"));
    }

    /// Anchors an image at the cursor: a hidden link on its top-left cell,
    /// so it scrolls, reflows and clears with the text, then moves the
    /// cursor as the image's protocol does.
    fn place(
        &mut self,
        picture: std::sync::Arc<termos_render::graphics::Picture>,
        key: u64,
        size: Option<(u32, u32)>,
        after: After,
    ) {
        let (cw, ch) = self.cell();
        let natural = (
            picture.width().div_ceil(u32::from(cw)),
            picture.height().div_ceil(u32::from(ch)),
        );
        let (cols, rows) = match size {
            Some((c, r)) if c > 0 && r > 0 => (c, r),
            Some((c, _)) if c > 0 => (c, (c * natural.1).div_ceil(natural.0.max(1))),
            Some((_, r)) if r > 0 => ((r * natural.0).div_ceil(natural.1.max(1)), r),
            _ => natural,
        };
        // Images larger than a screen are possible but pointless; bound
        // the cursor movement and the scan above the view.
        let cols = u16::try_from(cols.clamp(1, 1000)).unwrap_or(1000);
        let rows = u16::try_from(rows.clamp(1, 1000)).unwrap_or(1000);
        let anchor = self.images.place(crate::graphics::Placed {
            key,
            picture,
            cols,
            rows,
        });
        let col = u16::try_from(self.term.grid().cursor.point.column.0).unwrap_or(0);
        let mut seq = format!(
            "\x1b7\x1b]8;id=termos-image-{anchor};{ANCHOR}{anchor}\x1b\\ \x1b]8;;\x1b\\\x1b8"
        );
        match after {
            After::Below => {
                seq.push_str(&"\n".repeat(usize::from(rows)));
                seq.push_str(&format!("\x1b[{}G", u32::from(col) + 1));
            }
            After::Right => {
                seq.push_str(&"\n".repeat(usize::from(rows) - 1));
                seq.push_str(&format!("\x1b[{}G", u32::from(col) + u32::from(cols) + 1));
            }
            After::Stay => {}
        }
        self.parse(seq.as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blocks::BlockState;

    fn screen(vt: &AlacrittyVt) -> String {
        let (c, r) = vt.size();
        let mut g = Grid::new(c, r);
        let area = g.area();
        vt.render_into(&mut g, area);
        g.to_text()
    }

    #[test]
    fn programs_links_reach_the_grid() {
        let mut vt = AlacrittyVt::new(30, 2, 0);
        vt.advance(
            b"\x1b]8;;https://example.com/a\x1b\\docs\x1b]8;;\x1b\\ \
              \x1b]8;;javascript:alert(1)\x1b\\bad\x1b]8;;\x1b\\ \
              \x1b]8;;termos-image:3\x1b\\img\x1b]8;;\x1b\\",
        );
        let mut g = Grid::new(30, 2);
        let area = g.area();
        vt.render_into(&mut g, area);
        assert_eq!(g.row_text(0).trim_end(), "docs bad img");
        for x in 0..4 {
            assert_eq!(g.link_at(x, 0), Some("https://example.com/a"), "{x}");
        }
        for x in 4..12 {
            assert_eq!(g.link_at(x, 0), None, "{x}");
        }
        assert_eq!(g.links().len(), 1);
        assert_eq!(vt.link_at(1, 0).as_deref(), Some("https://example.com/a"));
        assert_eq!(vt.link_at(6, 0), None);
        let rows = vt.view_rows();
        assert_eq!(
            rows[0].links,
            vec![(0, 4, "https://example.com/a".to_owned())]
        );
        assert!(rows[0].text.starts_with("docs bad img"));
    }

    #[test]
    fn view_rows_place_wide_characters_and_wraps() {
        // 14 cells: three rows of six.
        let mut vt = AlacrittyVt::new(6, 3, 0);
        vt.advance("界ab https://x".as_bytes());
        let rows = vt.view_rows();
        assert!(rows[0].wraps);
        assert_eq!(&rows[0].cells[..3], &[(0, 2), (2, 1), (3, 1)]);
        assert!(rows[0].text.starts_with("界ab"));
    }

    #[test]
    fn text_and_cursor_movement() {
        let mut vt = AlacrittyVt::new(10, 3, 100);
        vt.advance(b"hello\r\nworld\x1b[1;8Hx");
        assert_eq!(screen(&vt), "hello  x\nworld\n\n");
        let cur = vt.cursor().expect("visible");
        assert_eq!((cur.x, cur.y), (8, 0));
    }

    #[test]
    fn colour_queries_answer_the_outer_terminal_colours() {
        let mut vt = AlacrittyVt::new(10, 1, 0);
        use termos_render::color::Rgb;
        vt.set_default_colors(Rgb::new(0x11, 0x22, 0x33), Rgb::new(0xfa, 0xfa, 0xfa));
        vt.advance(b"\x1b]11;?\x1b\\\x1b]10;?\x07");
        let replies: Vec<String> = vt
            .take_events()
            .into_iter()
            .filter_map(|e| match e {
                VtEvent::Reply(r) => Some(String::from_utf8_lossy(&r).into_owned()),
                _ => None,
            })
            .collect();
        assert_eq!(
            replies,
            [
                "\x1b]11;rgb:fafa/fafa/fafa\x1b\\",
                "\x1b]10;rgb:1111/2222/3333\x07"
            ]
        );
        // A colour the program set itself wins.
        vt.advance(b"\x1b]11;#000000\x07\x1b]11;?\x07");
        let ev = vt.take_events();
        assert!(ev.contains(&VtEvent::Reply(b"\x1b]11;rgb:0000/0000/0000\x07".to_vec())));
    }

    #[test]
    fn kitty_keyboard_modes_are_tracked_and_bounded() {
        let mut vt = AlacrittyVt::new(10, 2, 0);
        vt.advance(b"\x1b[>7u\x1b[?u");
        assert_eq!(vt.modes().kitty_flags, 7);
        let replies: Vec<_> = vt.take_events();
        assert!(
            replies.contains(&VtEvent::Reply(b"\x1b[?7u".to_vec())),
            "the reply lists the flags: {replies:?}"
        );
        // Unknown bits are not claimed.
        assert_eq!(mask_keyboard_report(b"\x1b[?95u".to_vec()), b"\x1b[?31u");
        vt.advance(b"\x1b[<u");
        assert_eq!(vt.modes().kitty_flags, 0);
        // Enough pushes to overflow the emulator's own stack (which would
        // panic): the guard drops the excess.
        vt.advance(&b"\x1b[>25u".repeat(5000));
        assert_eq!(vt.modes().kitty_flags, 25);
        vt.advance(b"still alive");
        assert!(screen(&vt).contains("still"));
    }

    fn replies(vt: &mut AlacrittyVt) -> Vec<String> {
        vt.take_events()
            .into_iter()
            .filter_map(|e| match e {
                VtEvent::Reply(r) => Some(String::from_utf8_lossy(&r).into_owned()),
                _ => None,
            })
            .collect()
    }

    fn kitty_rgba(id: u32, w: u32, h: u32, extra: &str) -> Vec<u8> {
        use base64::Engine as _;
        let data =
            base64::engine::general_purpose::STANDARD.encode(vec![200u8; (w * h * 4) as usize]);
        format!("\x1b_Ga=T,f=32,s={w},v={h},i={id}{extra};{data}\x1b\\").into_bytes()
    }

    #[test]
    fn kitty_images_anchor_to_the_text() {
        let mut vt = AlacrittyVt::new(20, 6, 100);
        vt.set_cell_px(Some(termos_render::caps::PxSize {
            width: 10,
            height: 20,
        }));
        vt.advance(b"ab");
        // 30×40 px is 3×2 cells of 10×20.
        vt.advance(&kitty_rgba(7, 30, 40, ""));
        assert_eq!(replies(&mut vt), ["\x1b_Gi=7;OK\x1b\\"]);
        let imgs = vt.images();
        assert_eq!(imgs.len(), 1);
        assert_eq!(
            (imgs[0].x, imgs[0].y, imgs[0].cols, imgs[0].rows),
            (2, 0, 3, 2)
        );
        // The cursor is right of the image, on its last row.
        let c = vt.cursor().expect("cursor");
        assert_eq!((c.x, c.y), (5, 1));
        // Scrolling moves it up, past the top (partly visible), then away.
        vt.advance(b"\r\n\n\n\n\n");
        let imgs = vt.images();
        assert_eq!(imgs.len(), 1);
        assert_eq!(imgs[0].y, -1, "one row above the view, one still in it");
        vt.advance(b"\n\n");
        assert!(vt.images().is_empty(), "scrolled away");
        // Clearing the screen clears images with the text.
        vt.advance(&kitty_rgba(8, 10, 20, ",C=1"));
        assert_eq!(vt.images().len(), 1);
        vt.advance(b"\x1b[H\x1b[2J");
        assert!(vt.images().is_empty());
        // The anchor never shows as a link or in the text.
        assert!(!screen(&vt).contains("termos-image"));
    }

    #[test]
    fn kitty_transmissions_in_chunks_files_refused_and_queries() {
        use base64::Engine as _;
        let mut vt = AlacrittyVt::new(20, 4, 0);
        let b64 = base64::engine::general_purpose::STANDARD.encode(vec![9u8; 2 * 2 * 4]);
        let (a, b) = b64.split_at(8);
        vt.advance(format!("\x1b_Ga=T,f=32,s=2,v=2,i=3,m=1;{a}\x1b\\").as_bytes());
        assert!(vt.images().is_empty(), "not complete yet");
        vt.advance(format!("\x1b_Gm=0;{b}\x1b\\").as_bytes());
        assert_eq!(vt.images().len(), 1);
        assert_eq!(replies(&mut vt), ["\x1b_Gi=3;OK\x1b\\"]);
        // A file transmission is refused, visibly.
        let path = base64::engine::general_purpose::STANDARD.encode("/etc/passwd");
        vt.advance(format!("\x1b_Ga=T,t=f,f=100,i=4;{path}\x1b\\").as_bytes());
        let r = replies(&mut vt);
        assert!(r[0].starts_with("\x1b_Gi=4;EBADF"), "{r:?}");
        // The support query, quiet errors, put by id.
        vt.advance(b"\x1b_Ga=q,i=31,s=1,v=1,f=24;AAAA\x1b\\");
        assert_eq!(replies(&mut vt), ["\x1b_Gi=31;OK\x1b\\"]);
        vt.advance(b"\x1b_Ga=p,i=99,q=2\x1b\\");
        assert!(replies(&mut vt).is_empty(), "q=2 mutes errors");
        vt.advance(b"\x1b_Ga=p,i=3\x1b\\");
        assert_eq!(vt.images().len(), 2, "placed again");
        vt.advance(b"\x1b_Ga=d,d=A\x1b\\");
        assert!(vt.images().is_empty());
    }

    #[test]
    fn sixel_images_and_graphics_queries() {
        let mut vt = AlacrittyVt::new(20, 6, 0);
        vt.set_cell_px(Some(termos_render::caps::PxSize {
            width: 10,
            height: 20,
        }));
        vt.advance(b"\x1b[3C\x1bP0;1;0q\"1;1;20;6#1;2;100;0;0!20~\x1b\\");
        let imgs = vt.images();
        assert_eq!(imgs.len(), 1);
        assert_eq!(
            (imgs[0].x, imgs[0].y, imgs[0].cols, imgs[0].rows),
            (3, 0, 2, 1)
        );
        assert_eq!(imgs[0].picture.pixel(19, 5), [255, 0, 0, 255]);
        let c = vt.cursor().expect("cursor");
        assert_eq!((c.x, c.y), (3, 1), "below the image, in its column");
        vt.advance(b"\x1b[16t\x1b[14t\x1b[c\x1b[?1;1;0S\x1b[?2;1;0S");
        assert_eq!(
            replies(&mut vt),
            [
                "\x1b[6;20;10t",
                "\x1b[4;120;200t",
                "\x1b[?62;4;22c",
                "\x1b[?1;0;256S",
                "\x1b[?2;0;200;120S"
            ]
        );
    }

    #[test]
    fn colours_and_attributes_map() {
        let mut vt = AlacrittyVt::new(10, 1, 0);
        vt.advance(b"\x1b[1;31ma\x1b[0;38;2;1;2;3;48;5;200mb\x1b[0m");
        let mut g = Grid::new(10, 1);
        let area = g.area();
        vt.render_into(&mut g, area);
        let a = g.get(0, 0).expect("cell");
        assert_eq!(a.style.fg, Color::Indexed(1));
        assert!(a.style.attrs.contains(Attrs::BOLD));
        let b = g.get(1, 0).expect("cell");
        assert_eq!(b.style.fg, Color::rgb(1, 2, 3));
        assert_eq!(b.style.bg, Color::Indexed(200));
        let c = g.get(2, 0).expect("cell");
        assert_eq!(c.style, Style::new());
    }

    #[test]
    fn wide_chars_and_combining_marks() {
        let mut vt = AlacrittyVt::new(6, 1, 0);
        vt.advance("界e\u{301}".as_bytes());
        let mut g = Grid::new(6, 1);
        let area = g.area();
        vt.render_into(&mut g, area);
        assert_eq!(g.get(0, 0).map(|c| c.width), Some(2));
        assert!(g.get(1, 0).is_some_and(Cell::is_continuation));
        assert_eq!(g.get(2, 0).map(|c| c.symbol.as_str()), Some("e\u{301}"));
    }

    #[test]
    fn events_title_bell_reply_clipboard() {
        let mut vt = AlacrittyVt::new(10, 2, 0);
        vt.advance(b"\x1b]2;my title\x07\x07\x1b[6n\x1b]52;c;aGk=\x07");
        let ev = vt.take_events();
        assert!(ev.contains(&VtEvent::Title("my title".into())), "{ev:?}");
        assert!(ev.contains(&VtEvent::Bell), "{ev:?}");
        assert!(
            ev.contains(&VtEvent::Reply(b"\x1b[1;1R".to_vec())),
            "{ev:?}"
        );
        assert!(ev.contains(&VtEvent::Clipboard("hi".into())), "{ev:?}");
        assert!(vt.take_events().is_empty());
    }

    #[test]
    fn modes_track_program_requests() {
        let mut vt = AlacrittyVt::new(10, 2, 0);
        assert_eq!(
            vt.modes(),
            VtModes {
                alternate_scroll: vt.modes().alternate_scroll,
                ..VtModes::default()
            }
        );
        vt.advance(b"\x1b[?1000h\x1b[?1006h\x1b[?2004h\x1b[?1h\x1b[?1049h\x1b[?1004h");
        let m = vt.modes();
        assert!(m.mouse_report && m.sgr_mouse && m.bracketed_paste);
        assert!(m.app_cursor && m.alt_screen && m.focus_events);
        assert!(!m.mouse_motion);
        vt.advance(b"\x1b[?25l");
        assert!(vt.cursor().is_none());
    }

    #[test]
    fn scrollback_and_line_text() {
        let mut vt = AlacrittyVt::new(8, 2, 100);
        vt.advance(b"one\r\ntwo\r\nthree\r\nfour");
        assert_eq!(vt.history_size(), 2);
        assert_eq!(vt.line_text(-2), "one");
        assert_eq!(vt.line_text(1), "four");
        vt.scroll(1);
        assert_eq!(vt.display_offset(), 1);
        assert_eq!(screen(&vt), "two\nthree\n");
        assert!(vt.cursor().is_none(), "cursor is off-screen while scrolled");
        vt.scroll_to_bottom();
        assert_eq!(screen(&vt), "three\nfour\n");
    }

    #[test]
    fn logical_lines_join_what_the_pane_wrapped() {
        let mut vt = AlacrittyVt::new(8, 3, 100);
        // "key=" then a long token, wrapped twice; a space at a wrap.
        vt.advance(b"key=sk-0123456789ab\r\nhello   world\r\nend");
        let history = i32::try_from(vt.history_size()).expect("small");
        assert_eq!(vt.line_text(-history), "key=sk-0", "the rows as shown");
        assert_eq!(
            vt.logical_lines(),
            ["key=sk-0123456789ab", "hello   world", "end"]
        );
    }

    #[test]
    fn resize_reflows() {
        let mut vt = AlacrittyVt::new(10, 2, 10);
        vt.advance(b"abcdefgh");
        vt.resize(4, 3);
        assert_eq!(vt.size(), (4, 3));
        // The wrapped text may move partly into history; together it is all there.
        let history = i32::try_from(vt.history_size()).expect("small");
        let all: Vec<String> = (-history..3).map(|l| vt.line_text(l)).collect();
        let joined = all.join("|");
        assert!(joined.contains("abcd|efgh"), "{joined}");
    }

    #[test]
    fn wide_char_survives_one_column_resize() {
        // Minimized from a vt_advance fuzz case that exhausted memory.
        let mut vt = AlacrittyVt::new(40, 10, 50);
        vt.advance("+\u{cd75}".as_bytes());
        vt.resize(1, 1);
        assert_eq!(vt.size(), (MIN_COLS, 1));
        vt.resize(7, 7);
        let history = i32::try_from(vt.history_size()).expect("small");
        let all: String = (-history..7).map(|l| vt.line_text(l)).collect();
        assert!(all.contains('\u{cd75}'), "{all:?}");
        // The exact fuzz input, replayed the way the target does.
        let input = [
            43u8, 236, 181, 181, 28, 181, 246, 254, 252, 0, 252, 9, 0, 0, 0, 0, 254, 252, 6,
        ];
        let mut vt = AlacrittyVt::new(40, 10, 50);
        for chunk in input.split(|&b| b == 0xFE) {
            match chunk.first() {
                Some(&op) if op >= 0xF0 => {
                    let arg = chunk.get(1).copied().unwrap_or(1);
                    vt.resize(u16::from(arg % 120) + 1, u16::from(arg % 50) + 1);
                }
                _ => vt.advance(chunk),
            }
        }
        assert_eq!(vt.size(), (7, 7));
    }

    #[test]
    fn osc7_reports_cwd() {
        let mut vt = AlacrittyVt::new(10, 2, 0);
        let dir = PathBuf::from("/home/u/my dir");
        for host in ["", "localhost"] {
            vt.advance(format!("\x1b]7;file://{host}/home/u/my%20dir\x07").as_bytes());
            assert!(vt.take_events().contains(&VtEvent::Cwd(dir.clone())));
        }
        // A shell on another machine.
        vt.advance(b"\x1b]7;file://web1.invalid/home/u/my%20dir\x07");
        assert!(
            vt.take_events()
                .contains(&VtEvent::RemoteCwd("web1.invalid".into(), dir))
        );
        assert_eq!(scan_osc7(b"no osc here"), None);
    }

    #[test]
    fn program_sync_updates_can_be_flushed() {
        let mut vt = AlacrittyVt::new(10, 1, 0);
        vt.advance(b"\x1b[?2026hpartial");
        assert!(vt.sync_deadline().is_some());
        assert_eq!(screen(&vt), "\n");
        vt.flush_sync();
        assert_eq!(screen(&vt), "partial\n");
        assert!(vt.sync_deadline().is_none());
    }

    /// A shell session as bash with TermOS's integration writes it.
    /// A command whose output is longer than the history, or that cleared
    /// the screen, is still the last one (D-134).
    #[test]
    fn a_command_whose_prompt_is_gone_is_still_found() {
        let run = |vt: &mut AlacrittyVt, line: &str, out: &str, exit: i32| {
            vt.advance(
                format!("\x1b]133;A\x07$ \x1b]133;B\x07{line}\r\n\x1b]633;E;{line}\x07\x1b]133;C\x07{out}\x1b]133;D;{exit}\x07")
                    .as_bytes(),
            );
        };
        let long: String = (0..60).map(|i| format!("out {i}\r\n")).collect();
        let mut vt = AlacrittyVt::new(20, 5, 20);
        run(&mut vt, "ls", "a\r\n", 0);
        run(&mut vt, "make", &long, 2);
        vt.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07");
        let b = vt.blocks();
        let last = b
            .iter()
            .rev()
            .find(|b| b.state == BlockState::Finished)
            .expect("the command");
        assert_eq!((last.command.as_str(), last.exit), ("make", Some(2)));
        assert!(last.cut);
        assert_eq!(last.output.last().map(String::as_str), Some("out 59"));
        assert!(last.output.len() > 15 && last.output.len() < 30);

        let mut vt = AlacrittyVt::new(20, 5, 20);
        run(&mut vt, "ls", "a\r\n", 0);
        run(
            &mut vt,
            "clear && x",
            "\x1b[H\x1b[2J\x1b[3Jnot found\r\n",
            127,
        );
        vt.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07");
        let b = vt.blocks();
        let last = b
            .iter()
            .rev()
            .find(|b| b.state == BlockState::Finished)
            .expect("the command");
        assert_eq!(
            (last.command.as_str(), last.exit),
            ("clear && x", Some(127))
        );
        assert!(
            last.cut && last.output.contains(&"not found".to_owned()),
            "{last:?}"
        );

        // bash's marks: no command line, and empty lines after it.
        let bash = |vt: &mut AlacrittyVt, line: &str, out: &str, exit: i32| {
            vt.advance(
                format!("\x1b]133;A\x07$ \x1b]133;B\x07{line}\r\n\x1b]133;C\x07{out}\x1b]133;D;{exit}\x07")
                    .as_bytes(),
            );
        };
        let empty = b"\x1b]133;A\x07$ \x1b]133;B\x07\r\n\x1b]133;D;1\x07";
        for clear in ["\x1b[H\x1b[J", "\x1b[H\x1b[2J\x1b[3J", long.as_str()] {
            let mut vt = AlacrittyVt::new(20, 5, 20);
            bash(&mut vt, "echo good", "good\r\n", 0);
            vt.advance(empty);
            bash(
                &mut vt,
                "clear; ls /a/long/one",
                &format!("{clear}broken\r\n"),
                2,
            );
            vt.advance(empty);
            vt.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07");
            let b = vt.blocks();
            let last = b
                .iter()
                .rev()
                .find(|b| b.state == BlockState::Finished && b.exit.is_some())
                .expect("the command");
            assert_eq!(
                (last.command.as_str(), last.exit, last.cut),
                ("clear; ls /a/long/one", Some(2), true),
                "{b:?}"
            );
            assert!(last.output.iter().any(|l| l == "broken"), "{last:?}");
        }

        // What a program prints does not change what was run.
        let mut vt = AlacrittyVt::new(40, 5, 20);
        run(&mut vt, "cat log", "\x1b]633;E;make test\x07text\r\n", 1);
        assert_eq!(vt.blocks()[0].command, "cat log");
    }

    #[test]
    fn a_folder_with_control_characters_is_not_taken() {
        assert_eq!(
            scan_osc7(b"\x1b]7;file://h/a%20b\x07"),
            Some(("h".to_owned(), PathBuf::from("/a b")))
        );
        assert_eq!(scan_osc7(b"\x1b]7;file://h/tmp%1b[201~%0dx\x07"), None);
    }

    const SESSION: &[u8] = b"\x1b]133;D;0\x07\x1b]133;A\x07\x1b[1m$\x1b[0m \x1b]133;B\x07ls -x\r\n\x1b]133;C\x07a\r\nb\r\n\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B\x07false\r\n\x1b]133;C\x07\x1b]133;D;1\x07\x1b]133;A\x07$ \x1b]133;B\x07\r\n\x1b]133;D;1\x07\x1b]133;A\x07$ \x1b]133;B\x07";

    #[test]
    fn command_blocks_from_shell_marks() {
        use crate::blocks::BlockState;
        let mut vt = AlacrittyVt::new(20, 8, 100);
        vt.advance(SESSION);
        let blocks = vt.blocks();
        let summary: Vec<_> = blocks
            .iter()
            .map(|b| {
                (
                    b.prompt_line,
                    b.command.as_str(),
                    b.output.clone(),
                    b.exit,
                    b.state,
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                (
                    0,
                    "ls -x",
                    vec!["a".to_owned(), "b".to_owned()],
                    Some(0),
                    BlockState::Finished
                ),
                (3, "false", vec![], Some(1), BlockState::Finished),
                // An empty line: no command, and its status does not count.
                (4, "", vec![], None, BlockState::Finished),
                (5, "", vec![], None, BlockState::Prompt),
            ]
        );
        assert_eq!(blocks[0].output_rows, Some((1, 2)));
        // The failed command is marked at the end of its line; the marks
        // themselves are invisible.
        let text = screen(&vt);
        assert_eq!(
            text.lines().nth(3),
            Some("$ false          \u{2717} 1"),
            "{text}"
        );
        assert!(!text.contains("termos-block"));
        // A command that is running.
        vt.advance(b"sleep 1\r\n\x1b]133;C\x07zz");
        let last = vt.blocks().pop().expect("a block");
        assert_eq!(last.state, BlockState::Running);
        assert_eq!(
            (last.command.as_str(), last.output),
            ("sleep 1", vec!["zz".to_owned()])
        );
    }

    #[test]
    fn block_output_ends_where_the_next_prompt_starts() {
        let mut vt = AlacrittyVt::new(10, 6, 100);
        // Output without a final newline, then a long wrapped line.
        vt.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07printf\r\n\x1b]133;C\x07foo\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B\x07x\r\n\x1b]133;C\x07abcdefghijklmnopq\r\n\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B\x07");
        let blocks = vt.blocks();
        assert_eq!(blocks[0].output, vec!["foo".to_owned()]);
        assert_eq!(blocks[1].output, vec!["abcdefghijklmnopq".to_owned()]);
        // VS Code's command line wins over the screen.
        vt.advance(b"\x1b]633;E;echo a\\x3bb\x07echo a;b\r\n\x1b]133;C\x07a\r\n\x1b]133;D;0\x07");
        let b = vt.blocks().pop().expect("a block");
        assert_eq!(b.command, "echo a;b");
        // Clearing the screen and history clears the blocks with them.
        vt.advance(b"\x1b[H\x1b[2J\x1b[3J");
        assert!(vt.blocks().is_empty());
    }

    #[test]
    fn a_program_that_asks_about_its_status_keeps_its_place() {
        let mut vt = AlacrittyVt::new(20, 3, 0);
        vt.advance(b"\x1b]7501;?\x07\x1b]7501;?\x1b\\\x1b[c\x1b]7501;?:x\x07");
        assert_eq!(
            vt.take_events(),
            [
                VtEvent::AsksStatus { bel: true },
                VtEvent::AsksStatus { bel: false },
                VtEvent::Reply(b"\x1b[?62;4;22c".to_vec()),
            ]
        );
    }

    #[test]
    fn reports_prompts_and_resets_come_in_order() {
        use crate::program_status::{Message, Record, State};
        let mut vt = AlacrittyVt::new(20, 3, 0);
        // Split anywhere.
        for b in b"\x1b]7501;state=working\x07\x1b]133;A\x07\x1b]133;A;k=s\x07\x1b[!p\x1bc\x1b]7501;state=clear\x1b\\"
        {
            vt.advance(&[*b]);
        }
        assert_eq!(
            vt.take_events(),
            [
                VtEvent::Status(Message::Set(None, Record::new(State::Working))),
                VtEvent::Prompt,
                VtEvent::Reset,
                VtEvent::Status(Message::Clear(None)),
            ]
        );
    }

    #[test]
    fn notifications_become_events() {
        let mut vt = AlacrittyVt::new(10, 2, 0);
        vt.advance(b"\x1b]9;Build done\x07\x1b]777;notify;Codex;Approve?\x1b\\\x1b]99;i=1:d=0;Hi\x1b\\\x1b]99;i=1:p=body;there\x1b\\\x1b]9;4;1;20\x07");
        let notes: Vec<_> = vt
            .take_events()
            .into_iter()
            .filter_map(|e| match e {
                VtEvent::Notify(n) => Some((n.title, n.body)),
                _ => None,
            })
            .collect();
        assert_eq!(
            notes,
            vec![
                (String::new(), "Build done".to_owned()),
                ("Codex".to_owned(), "Approve?".to_owned()),
                ("Hi".to_owned(), "there".to_owned()),
            ]
        );
        assert_eq!(screen(&vt), "\n\n");
    }

    #[test]
    fn a_mark_and_its_prompt_may_come_in_separate_reads() {
        let mut vt = AlacrittyVt::new(20, 5, 100);
        vt.advance(b"\x1b]133;A\x07");
        vt.advance(b"$ ");
        let b = vt.blocks();
        assert_eq!(b.len(), 1, "{b:?}");
        assert_eq!(b[0].state, crate::blocks::BlockState::Prompt);
    }

    const PROMPT: &[u8] = b"\x1b]133;A\x07$ \x1b]133;B\x07";

    /// Who waits for a command learns how it stands, by its block.
    #[test]
    fn how_a_command_stands() {
        use crate::blocks::Command;
        let stands = |vt: &AlacrittyVt, from| {
            vt.command(from).map(|c| match c {
                Command::Running { block } => (block, None),
                Command::Finished { block, exit, .. } => (block, Some(exit)),
            })
        };
        let mut vt = AlacrittyVt::new(20, 5, 100);
        assert_eq!((vt.command(None), vt.typed_into()), (None, None));
        vt.advance(PROMPT);
        assert_eq!((vt.command(None), vt.typed_into()), (None, Some(0)));
        vt.advance(b"false\r\n\x1b]133;C\x07");
        assert_eq!(stands(&vt, None), Some((0, None)));
        assert_eq!(vt.typed_into(), Some(0), "the program reads it");
        vt.advance(b"\x1b]133;D;1\x07");
        assert_eq!(stands(&vt, None), Some((0, Some(Some(1)))));
        // The next prompt is not there yet, but what is typed is for it.
        assert_eq!((vt.typed_into(), vt.command(Some(1))), (Some(1), None));
        // An empty line, and one given up with Ctrl-C, are no commands.
        vt.advance(PROMPT);
        vt.advance(b"\r\n\x1b]133;D;1\x07");
        vt.advance(PROMPT);
        vt.advance(b"make^C\r\n\x1b]133;D;130\x07");
        vt.advance(PROMPT);
        assert_eq!(stands(&vt, None), Some((0, Some(Some(1)))));
        assert_eq!(vt.command(Some(1)), None);
        vt.advance(b"make\r\n\x1b]133;C\x07\x1b]133;D;0\x07");
        assert_eq!(stands(&vt, Some(1)), Some((3, Some(Some(0)))));
        // Bash before 4.4 does not say that a command runs, nor how it ended.
        let mut vt = AlacrittyVt::new(20, 5, 100);
        vt.advance(PROMPT);
        vt.advance(b"\r\n\x1b]133;D;0\x07");
        vt.advance(PROMPT);
        vt.advance(b"make\r\n");
        assert_eq!(stands(&vt, None), Some((1, None)));
        vt.advance(b"\x1b]133;D;0\x07");
        assert_eq!(stands(&vt, None), Some((1, Some(None))));
    }

    /// What somebody looks for is not found in the line that was typed.
    #[test]
    fn what_commands_print_is_told_from_what_is_typed() {
        let mut vt = AlacrittyVt::new(20, 6, 100);
        vt.collect(true, false);
        vt.advance(b"motd\r\n");
        vt.advance(PROMPT);
        vt.advance(b"echo old\r\n\x1b]133;C\x07old\r\n\x1b]133;D;0\x07");
        assert_eq!(vt.take_printed(), b"motd\r\n\nold\r\n\n");
        vt.advance(PROMPT);
        vt.advance(b"echo ready");
        assert_eq!(vt.take_printed(), b"");
        vt.advance(b"\r\n\x1b]133;C\x07rea");
        vt.advance(b"dy");
        assert_eq!(vt.take_printed(), b"ready");
        assert_eq!(vt.printed_on_screen(Some(1)), ["", "ready", ""]);
        assert_eq!(vt.printed_on_screen(Some(2)), [""; 0]);
        assert!(vt.printed_on_screen(None).contains(&"old".to_owned()));
        // The command's last line ends with it, and the next prompt is none.
        vt.advance(b"\x1b]133;D;0\x07");
        vt.advance(PROMPT);
        assert_eq!(vt.take_printed(), b"\n");
        // Its own line has scrolled away: all of the screen is its output.
        vt.advance(b"x\r\n\x1b]133;C\x07");
        vt.advance(b"1\r\n2\r\n3\r\n4\r\n5\r\n6\r\nabcdefghijklmnopqrstuvwxyz");
        let screen = vt.printed_on_screen(Some(2));
        assert_eq!(screen, ["3", "4", "5", "6", "abcdefghijklmnopqrstuvwxyz"]);
        assert_eq!(vt.cursor_line(), "abcdefghijklmnopqrstuvwxyz");
        // A line without an end: what is right before the cursor.
        vt.advance(&[b'x'; 20 * 50]);
        vt.advance(b"Password:");
        let line = vt.cursor_line();
        assert_eq!((line.len(), line.ends_with("xPassword:")), (155, true));
        // Where marks say nothing of what counts, all of it does.
        vt.advance(b"\x1b]133;D;0\x07");
        vt.take_printed();
        vt.collect(true, true);
        vt.advance(b"still here");
        assert_eq!(vt.take_printed(), b"still here");
        vt.collect(false, false);
        vt.advance(b"more");
        assert_eq!(vt.take_printed(), b"");
    }
}
