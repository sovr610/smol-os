// SPDX-License-Identifier: GPL-3.0-or-later
//! The window for remote access (`web.open`, D-184): switch the page on, add
//! a device with a one-time code, change what one may do or sign it out, and
//! make links to look at a session.
//!
//! It is private ([`App::private`]): the code is for who sits here.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use qrcode::{Color, EcLevel, QrCode};
use ratatui_core::buffer::Buffer;
use ratatui_core::layout::Rect as TuiRect;
use termos_core::agents::{Calm, Place};
use termos_core::app::{App, AppEffect, AppWaker, tui_style};
use termos_core::config_edit;
use termos_core::input::{KeyCode, KeyEvent};
use termos_render::cell::{Attrs, Style};
use termos_render::theme::Theme;
use unicode_width::UnicodeWidthStr as _;

use crate::auth::{CODE_LASTS, Rights};
use crate::gate::{Listens, View, Web, home_url, lock};

/// What Tailscale on this computer says.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Tailnet {
    /// This computer's name there, `box.tail1234.ts.net`.
    pub name: String,
    /// It leads what comes there to our port.
    pub serves: bool,
}

/// Asks Tailscale, which can take a moment: on a thread of its own.
pub type AskTailnet = Arc<dyn Fn(u16) -> Option<Tailnet> + Send + Sync>;

/// Asks the `tailscale` program, where there is one.
pub fn ask_tailscale(port: u16) -> Option<Tailnet> {
    let run = |args: &[&str]| {
        let out = std::process::Command::new("tailscale")
            .args(args)
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .ok()?;
        out.status.success().then_some(out.stdout)
    };
    let status = run(&["status", "--json", "--peers=false"])?;
    let serve = run(&["serve", "status", "--json"]).unwrap_or_default();
    read_tailscale(&status, &serve, port)
}

fn read_tailscale(status: &[u8], serve: &[u8], port: u16) -> Option<Tailnet> {
    let v: serde_json::Value = serde_json::from_slice(status).ok()?;
    let name = v["Self"]["DNSName"].as_str()?.trim_end_matches('.');
    let plain = |b: u8| b.is_ascii_alphanumeric() || b == b'.' || b == b'-';
    if name.is_empty() || !name.bytes().all(plain) {
        return None;
    }
    let serve = String::from_utf8_lossy(serve);
    let ours = [
        format!("http://127.0.0.1:{port}\""),
        format!("http://localhost:{port}\""),
    ];
    Some(Tailnet {
        name: name.to_owned(),
        serves: ours.iter().any(|o| serve.contains(o.as_str())),
    })
}

/// One way to the page.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Way {
    url: String,
    what: &'static str,
}

fn ways(v: &View, tail: Option<&Tailnet>, home: Option<String>) -> Vec<Way> {
    let mut out = Vec::new();
    let mut add = |url: String, what| out.push(Way { url, what });
    if let (Some(t), Listens::On(_)) = (tail.filter(|t| t.serves), &v.here) {
        add(format!("https://{}", t.name), "through Tailscale");
    }
    for n in &v.config.names {
        add(format!("https://{n}"), "through your web server");
    }
    if let (Some(url), Listens::On(_)) = (home, &v.home) {
        add(url, "on the home network; the browser warns once");
    }
    if let Listens::On(port) = v.here {
        add(
            format!("http://localhost:{port}"),
            "on this computer, or through an SSH tunnel",
        );
    }
    out
}

const TIMES: [(&str, Duration); 3] = [
    ("1 hour", Duration::from_hours(1)),
    ("8 hours", Duration::from_hours(8)),
    ("1 day", Duration::from_hours(24)),
];

/// What the window shows.
enum Page {
    List,
    /// Before anybody can reach it: on this computer, or at home too.
    SwitchOn {
        home: bool,
    },
    /// For a new device, or one that is there.
    Rights {
        of: Option<u64>,
        at: usize,
    },
    Code {
        text: String,
        rights: Rights,
        until: Instant,
        /// The devices that were there before.
        before: Vec<u64>,
        way: usize,
    },
    SignOut {
        id: u64,
        name: String,
    },
    Times {
        at: usize,
    },
    Link {
        secret: String,
        lasts: &'static str,
        way: usize,
    },
}

/// The window.
pub struct RemoteWindow {
    web: Web,
    config: PathBuf,
    session: Option<String>,
    page: Page,
    at: usize,
    message: Option<(String, bool)>,
    tail: Arc<Mutex<Option<Tailnet>>>,
    ask: AskTailnet,
    asked: Option<u16>,
    waker: Option<Arc<AppWaker>>,
    /// When the time left is drawn again, while a code is shown.
    tick: Instant,
    /// Keys that were meant for something else do nothing here: a program can
    /// have opened this window while the user typed.
    calm: Calm,
}

impl RemoteWindow {
    pub fn new(web: Web, config: PathBuf, ask: AskTailnet) -> Self {
        Self {
            web,
            config,
            session: None,
            page: Page::List,
            at: 0,
            message: None,
            tail: Arc::default(),
            ask,
            asked: None,
            waker: None,
            tick: Instant::now(),
            calm: Calm::starts(Instant::now()),
        }
    }

    /// Asks Tailscale once for each port, and again on `r`.
    fn ask_tailnet(&mut self, port: u16) {
        if self.asked == Some(port) {
            return;
        }
        self.asked = Some(port);
        let (ask, tail, waker) = (
            Arc::clone(&self.ask),
            Arc::clone(&self.tail),
            self.waker.clone(),
        );
        let work = move || {
            let found = ask(port);
            *lock(&tail) = found;
            if let Some(w) = waker {
                w.wake();
            }
        };
        let _ = std::thread::Builder::new()
            .name("tailscale".into())
            .spawn(work);
    }

    fn ways(&self, v: &View) -> Vec<Way> {
        let home = match v.home {
            Listens::On(port) => home_url(port),
            _ => None,
        };
        ways(v, lock(&self.tail).as_ref(), home)
    }

    fn set(&mut self, key: &str, on: bool) -> AppEffect {
        let saved = config_edit::edit(&self.config, |doc| {
            config_edit::set(config_edit::table(doc, "web"), key, on);
        });
        match saved {
            Ok(()) => {
                self.message = None;
                AppEffect::Command("config.reload".into())
            }
            Err(e) => {
                self.message = Some((e, true));
                AppEffect::Redraw
            }
        }
    }

    fn rows(v: &View) -> usize {
        v.devices.len() + v.links.len()
    }

    fn on_list(&mut self, k: KeyCode) -> AppEffect {
        let v = self.web.view();
        let rows = Self::rows(&v);
        self.at = self.at.min(rows.saturating_sub(1));
        let device = v.devices.get(self.at).map(|(d, _)| d.clone());
        let on = matches!(v.here, Listens::On(_)) || matches!(v.home, Listens::On(_));
        match k {
            KeyCode::Esc | KeyCode::Char('q') => return AppEffect::Close,
            KeyCode::Up | KeyCode::Char('k') => self.at = self.at.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => {
                self.at = (self.at + 1).min(rows.saturating_sub(1));
            }
            KeyCode::Char('o') if v.config.enabled => return self.set("enabled", false),
            KeyCode::Char('o') => self.page = Page::SwitchOn { home: false },
            KeyCode::Char('h') if v.config.home_network => {
                return self.set("home-network", false);
            }
            KeyCode::Char('h') => self.page = Page::SwitchOn { home: true },
            KeyCode::Char('r') => self.asked = None,
            KeyCode::Char('a' | 's') if !on => {
                self.message = Some(("Switch it on first (o)".into(), true));
            }
            KeyCode::Char('a') => self.page = Page::Rights { of: None, at: 1 },
            KeyCode::Char('s') => self.page = Page::Times { at: 0 },
            KeyCode::Enter => {
                if let Some(d) = device {
                    let at = Rights::EACH.iter().position(|r| *r == d.rights);
                    self.page = Page::Rights {
                        of: Some(d.id),
                        at: at.unwrap_or(0),
                    };
                }
            }
            KeyCode::Char('x') | KeyCode::Delete => {
                if let Some(d) = device {
                    self.page = Page::SignOut {
                        id: d.id,
                        name: d.name,
                    };
                } else if let Some((l, _)) = v.links.get(self.at.wrapping_sub(v.devices.len())) {
                    self.web.end_link(l.id);
                    self.message = Some(("The link is no longer good".into(), false));
                }
            }
            _ => return AppEffect::None,
        }
        AppEffect::Redraw
    }

    fn chose_rights(&mut self, of: Option<u64>, rights: Rights) {
        self.page = Page::List;
        let Some(id) = of else {
            let before = self.web.view().devices.iter().map(|(d, _)| d.id).collect();
            match self.web.new_code(rights) {
                Ok(code) => {
                    self.page = Page::Code {
                        text: code.expose().to_owned(),
                        rights,
                        until: Instant::now() + CODE_LASTS,
                        before,
                        way: 0,
                    };
                }
                Err(e) => self.message = Some((e.to_string(), true)),
            }
            return;
        };
        self.message = Some(match self.web.set_rights(id, rights) {
            Ok(()) => (format!("It may now: {}", rights.words()), false),
            Err(e) => (e.to_string(), true),
        });
    }

    fn back(&mut self) {
        if matches!(self.page, Page::Code { .. }) {
            self.web.forget_code();
        }
        self.page = Page::List;
    }

    /// The code was used, or its time is over.
    fn look_at_code(&mut self) {
        let Page::Code { before, .. } = &self.page else {
            return;
        };
        if self.web.code_until().is_some() {
            return;
        }
        let devices = self.web.view().devices;
        let new = devices.iter().find(|(d, _)| !before.contains(&d.id));
        self.message = Some(match new {
            Some((d, _)) => (format!("{} signed in: {}", d.name, d.rights.words()), false),
            None => (
                "The code is no longer good: its time is over, or too many wrong ones came. Make a new one (a)".into(),
                true,
            ),
        });
        self.page = Page::List;
    }
}

impl Drop for RemoteWindow {
    fn drop(&mut self) {
        if matches!(self.page, Page::Code { .. }) {
            self.web.forget_code();
        }
    }
}

impl App for RemoteWindow {
    fn title(&self) -> String {
        "Remote access".into()
    }

    fn icon(&self) -> termos_render::icons::Icon {
        termos_render::icons::Icon::Network
    }

    fn private(&self) -> bool {
        true
    }

    fn focused(&mut self) {
        self.calm = Calm::starts(Instant::now());
    }

    fn placed(&mut self, place: &Place) {
        self.session = Some(place.session.clone());
    }

    fn set_waker(&mut self, waker: AppWaker) {
        let waker = Arc::new(waker);
        self.web.on_change(&waker);
        self.waker = Some(waker);
    }

    fn reopen(&self) -> Option<String> {
        Some("web.open".into())
    }

    fn handle_key(&mut self, key: KeyEvent) -> AppEffect {
        let k = key.code;
        if !self.calm.key(Instant::now()) || !key.mods.is_empty() {
            return AppEffect::None;
        }
        self.look_at_code();
        if matches!(self.page, Page::List) {
            self.message = None;
            return self.on_list(k);
        }
        if matches!(k, KeyCode::Esc | KeyCode::Char('q')) {
            self.back();
            return AppEffect::Redraw;
        }
        let count = self.ways(&self.web.view()).len().max(1);
        let step = |at: &mut usize, n: usize| match k {
            KeyCode::Up | KeyCode::Char('k') => *at = at.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => *at = (*at + 1).min(n - 1),
            _ => {}
        };
        match &mut self.page {
            Page::List => {}
            Page::SwitchOn { home } => {
                let key = if *home { "home-network" } else { "enabled" };
                if matches!(k, KeyCode::Char('y' | 'n')) {
                    self.page = Page::List;
                }
                if k == KeyCode::Char('y') {
                    return self.set(key, true);
                }
            }
            Page::Rights { of, at } => {
                step(at, Rights::EACH.len());
                if k == KeyCode::Enter {
                    let (of, rights) = (*of, Rights::EACH[*at]);
                    self.chose_rights(of, rights);
                }
            }
            Page::Times { at } => {
                step(at, TIMES.len());
                if k == KeyCode::Enter {
                    let (lasts, time) = TIMES[*at];
                    let Some(session) = self.session.clone() else {
                        self.back();
                        return AppEffect::Redraw;
                    };
                    match self.web.new_link(&session, time) {
                        Ok(s) => {
                            self.page = Page::Link {
                                secret: s.expose().to_owned(),
                                lasts,
                                way: 0,
                            };
                        }
                        Err(_) => {
                            self.back();
                            self.message = Some(("End another link first".into(), true));
                        }
                    }
                }
            }
            Page::SignOut { id, .. } => {
                let id = *id;
                if k == KeyCode::Char('y') {
                    self.message = Some(match self.web.sign_out(id) {
                        Ok(()) => ("Signed out".into(), false),
                        Err(e) => (e.to_string(), true),
                    });
                    self.page = Page::List;
                } else if k == KeyCode::Char('n') {
                    self.page = Page::List;
                }
            }
            Page::Code { way, .. } | Page::Link { way, .. } if k == KeyCode::Tab => {
                *way = (*way + 1) % count;
            }
            Page::Link { secret, way, .. } if k == KeyCode::Char('c') => {
                let (secret, way) = (secret.clone(), *way);
                let all = self.ways(&self.web.view());
                if let Some(w) = all.get(way) {
                    return AppEffect::CopyOnce(format!("{}/#look={secret}", w.url));
                }
            }
            Page::Code { .. } | Page::Link { .. } => return AppEffect::None,
        }
        AppEffect::Redraw
    }

    fn catch_up(&mut self) {
        self.look_at_code();
    }

    fn deadline(&self) -> Option<Instant> {
        matches!(self.page, Page::Code { .. }).then_some(self.tick)
    }

    fn on_timer(&mut self, now: Instant) -> AppEffect {
        self.tick = now + Duration::from_secs(1);
        self.look_at_code();
        AppEffect::Redraw
    }

    fn render(&mut self, area: TuiRect, buf: &mut Buffer, theme: &Theme) {
        let v = self.web.view();
        self.ask_tailnet(v.config.port);
        let mut p = Paper {
            area,
            buf,
            y: 0,
            theme,
        };
        if area.height < 6 || area.width < 30 {
            p.line("This window is too small", p.soft());
            return;
        }
        let all = self.ways(&v);
        match &self.page {
            Page::List => self.draw_list(&mut p, &v, &all),
            Page::SwitchOn { home } => {
                let (what, more) = if *home {
                    (
                        "Open it to the network this computer is in?",
                        "Everybody there can then try codes, and see the sign-in page. Do this at home, not in a café, a hotel or an office. Browsers warn of TermOS's own certificate.",
                    )
                } else {
                    (
                        "Switch remote access on?",
                        "TermOS then listens on this computer's own address. Only devices that you add get in.",
                    )
                };
                p.line(what, p.strong());
                p.line(more, p.soft());
                p.keys("y yes · n no");
            }
            Page::Rights { of, at } => {
                let what = if of.is_some() {
                    "What may it do from now on?"
                } else {
                    "What may the new device do?"
                };
                p.line(what, p.strong());
                p.skip();
                for (i, r) in Rights::EACH.iter().enumerate() {
                    p.choice(r.words(), i == *at);
                }
                p.skip();
                p.line(
                    "Who may type can run any command on this computer.",
                    p.soft(),
                );
                p.keys("↑↓ choose · Enter take it · Esc back");
            }
            Page::Times { at } => {
                let s = self.session.as_deref().unwrap_or("?");
                p.line(&format!("A link to look at session {s}, for"), p.strong());
                p.skip();
                for (i, (t, _)) in TIMES.iter().enumerate() {
                    p.choice(t, i == *at);
                }
                p.skip();
                p.line(
                    "Who has the link and can reach the address sees all that is on this session's screen.",
                    p.soft(),
                );
                p.keys("↑↓ choose · Enter make it · Esc back");
            }
            Page::SignOut { name, .. } => {
                p.line(&format!("Sign {name} out?"), p.strong());
                p.keys("y yes · n no");
            }
            Page::Code {
                text,
                rights,
                until,
                way,
                ..
            } => {
                let left = until.saturating_duration_since(Instant::now()).as_secs();
                p.line(&format!("Code: {text}"), p.strong());
                p.line(
                    &format!(
                        "Good once, for {}:{:02}. The device may: {}.",
                        left / 60,
                        left % 60,
                        rights.words()
                    ),
                    p.soft(),
                );
                let url = all.get(*way).map(|w| format!("{}/#code={text}", w.url));
                p.address(all.get(*way), url.as_deref());
                p.keys("Tab another address · Esc forget the code");
            }
            Page::Link { secret, lasts, way } => {
                p.line(&format!("A link to look, for {lasts}"), p.strong());
                let url = all.get(*way).map(|w| format!("{}/#look={secret}", w.url));
                if let Some(u) = &url {
                    p.wrapped(u, p.plain());
                }
                p.line("It is shown only now.", p.soft());
                p.address(all.get(*way), url.as_deref());
                p.keys("c copy · Tab another address · Esc done");
            }
        }
    }
}

impl RemoteWindow {
    fn draw_list(&self, p: &mut Paper<'_>, v: &View, all: &[Way]) {
        match (&v.here, v.config.enabled) {
            (_, false) => {
                p.line("Remote access is off", p.strong());
                p.line(
                    "Switch it on (o) to use TermOS from a browser or a phone. Only devices you add get in.",
                    p.soft(),
                );
            }
            (Listens::Failed(e), true) => p.line(&format!("It cannot be reached: {e}"), p.bad()),
            _ => p.line("Remote access is on", p.strong()),
        }
        if let Listens::Failed(e) = &v.home {
            p.line(&format!("Not on the home network: {e}"), p.bad());
        }
        for w in all {
            p.pair(&w.url, w.what);
        }
        if matches!(v.home, Listens::On(_)) && crate::names::home_address().is_none() {
            p.line(
                "This computer has no address on a home network now.",
                p.soft(),
            );
        }
        if v.config.enabled {
            let tail = lock(&self.tail).clone();
            match tail {
                Some(t) if !t.serves => p.line(
                    &format!(
                        "For Tailscale, run once: tailscale serve --bg {}",
                        v.config.port
                    ),
                    p.soft(),
                ),
                None if v.config.names.is_empty() => p.line(
                    "From outside and for notifications: install Tailscale here and on the phone",
                    p.soft(),
                ),
                _ => {}
            }
            if let (Listens::On(_), Some(f)) = (&v.home, &v.fingerprint) {
                p.line("The certificate at home has this SHA-256:", p.soft());
                p.wrapped(f, p.soft());
            }
        }
        p.skip();
        p.line("Devices", p.strong());
        if v.devices.is_empty() {
            p.line("None yet", p.soft());
        }
        let now = crate::auth::unix_now();
        for (i, (d, open)) in v.devices.iter().enumerate() {
            let days = d.until.saturating_sub(now).div_ceil(24 * 60 * 60);
            let is = if *open > 0 { ", open now" } else { "" };
            let told = if d.push.is_some() { ", is told" } else { "" };
            let text = format!(
                "{} · {} · {days} days left{told}{is}",
                d.name,
                d.rights.words()
            );
            p.choice(&text, self.at == i);
        }
        if !v.links.is_empty() {
            p.skip();
            p.line("Links to look", p.strong());
            for (i, (l, open)) in v.links.iter().enumerate() {
                let left = l.until.saturating_duration_since(Instant::now()).as_secs() / 60;
                let text = format!(
                    "session {} · {}:{:02} left · {open} watching",
                    l.session,
                    left / 60,
                    left % 60
                );
                p.choice(&text, self.at == v.devices.len() + i);
            }
        }
        if let Some((m, bad)) = &self.message {
            p.skip();
            p.line(m, if *bad { p.bad() } else { p.good() });
        }
        let on = if v.config.enabled { "off" } else { "on" };
        let home = if v.config.home_network {
            "not at home"
        } else {
            "at home too"
        };
        p.keys(&format!(
            "a add a device · s share a link · Enter rights · x sign out · o {on} · h {home}"
        ));
    }
}

/// Draws line by line.
struct Paper<'a> {
    area: TuiRect,
    buf: &'a mut Buffer,
    y: u16,
    theme: &'a Theme,
}

impl Paper<'_> {
    fn plain(&self) -> Style {
        Style::new().fg(self.theme.colors.fg)
    }
    fn strong(&self) -> Style {
        self.plain().attrs(Attrs::BOLD)
    }
    fn soft(&self) -> Style {
        Style::new().fg(self.theme.colors.muted)
    }
    fn bad(&self) -> Style {
        Style::new().fg(self.theme.colors.error)
    }
    fn good(&self) -> Style {
        Style::new().fg(self.theme.colors.accent)
    }

    fn width(&self) -> usize {
        usize::from(self.area.width.saturating_sub(2))
    }

    fn skip(&mut self) {
        self.y += 1;
    }

    fn put(&mut self, x: u16, text: &str, style: Style) {
        // The last two lines are the keys'.
        if self.y + 2 < self.area.height {
            let (x0, y) = (self.area.x + 1 + x, self.area.y + self.y);
            let room = self.width().saturating_sub(usize::from(x));
            self.buf.set_stringn(x0, y, text, room, tui_style(style));
        }
    }

    /// At blanks where there are some, else anywhere.
    fn wrapped(&mut self, text: &str, style: Style) {
        let room = self.width().max(1);
        let mut line = String::new();
        for c in text.chars() {
            line.push(c);
            if line.width() > room {
                let cut = line
                    .rfind(' ')
                    .map_or_else(|| line.len() - c.len_utf8(), |i| i + 1);
                let rest = line.split_off(cut);
                self.put(0, line.trim_end(), style);
                self.y += 1;
                line = rest;
            }
        }
        self.put(0, &line, style);
        self.y += 1;
    }

    fn line(&mut self, text: &str, style: Style) {
        self.wrapped(text, style);
    }

    fn pair(&mut self, url: &str, what: &str) {
        self.put(0, url, self.good());
        let x = u16::try_from(url.width() + 2).unwrap_or(u16::MAX);
        if usize::from(x) + what.width() > self.width() {
            self.y += 1;
            self.put(2, what, self.soft());
        } else {
            self.put(x, what, self.soft());
        }
        self.y += 1;
    }

    fn choice(&mut self, text: &str, here: bool) {
        let style = if here {
            self.plain().reversed()
        } else {
            self.plain()
        };
        self.put(0, &format!(" {text} "), style);
        self.y += 1;
    }

    fn keys(&mut self, text: &str) {
        let y = self.area.y + self.area.height - 1;
        let style = tui_style(self.soft());
        self.buf
            .set_stringn(self.area.x + 1, y, text, self.width(), style);
    }

    /// A way to the page, and the picture of `url`.
    fn address(&mut self, way: Option<&Way>, url: Option<&str>) {
        let (Some(way), Some(url)) = (way, url) else {
            self.line("There is no address yet", self.bad());
            return;
        };
        self.pair(&way.url, way.what);
        self.skip();
        let Ok(code) = QrCode::with_error_correction_level(url, EcLevel::L) else {
            return;
        };
        // Two rows of it in each line, with a light edge around it.
        let n = code.width();
        let dark = |x: usize, y: usize| {
            (2..n + 2).contains(&x)
                && (2..n + 2).contains(&y)
                && code[(x - 2, y - 2)] == Color::Dark
        };
        let side = n + 4;
        let rows = side.div_ceil(2);
        let free = usize::from(self.area.height.saturating_sub(self.y + 2));
        if rows > free || side > self.width() {
            self.line(
                "Make this window larger for a picture that a phone can scan.",
                self.soft(),
            );
            return;
        }
        let ink = Style::new()
            .fg(termos_render::color::Color::rgb(0, 0, 0))
            .bg(termos_render::color::Color::rgb(255, 255, 255));
        for r in 0..rows {
            let line: String = (0..side)
                .map(|x| match (dark(x, 2 * r), dark(x, 2 * r + 1)) {
                    (true, true) => '█',
                    (true, false) => '▀',
                    (false, true) => '▄',
                    (false, false) => ' ',
                })
                .collect();
            self.put(0, &line, ink);
            self.y += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use termos_core::agents::Agents;

    fn text(w: &mut RemoteWindow, cols: u16, rows: u16) -> String {
        let area = TuiRect::new(0, 0, cols, rows);
        let mut buf = Buffer::empty(area);
        w.catch_up();
        w.render(area, &mut buf, &Theme::default());
        let line = |y| {
            let cells = (0..cols).map(|x| buf[(x, y)].symbol().to_owned());
            cells.collect::<String>().trim_end().to_owned()
        };
        (0..rows).map(line).collect::<Vec<_>>().join("\n")
    }

    fn window(dir: &std::path::Path) -> (Web, RemoteWindow) {
        let web = Web::new(dir.join("web"), "test", Agents::default());
        let ask: AskTailnet = Arc::new(|_| None);
        let mut w = RemoteWindow::new(web.clone(), dir.join("config.toml"), ask);
        w.placed(&Place {
            session: "main".into(),
            pane: termos_core::ids::PaneId(1),
        });
        // It has been there for a while.
        w.calm = Calm::starts(Instant::now() - 2 * Calm::TIME);
        (web, w)
    }

    fn press(w: &mut RemoteWindow, k: KeyCode) -> AppEffect {
        w.handle_key(KeyEvent::plain(k))
    }

    #[test]
    fn it_is_off_until_the_user_switches_it_on() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (_, mut w) = window(dir.path());
        assert!(w.private());
        insta::assert_snapshot!("off", text(&mut w, 90, 12));
        // No code for a page that nobody can reach.
        press(&mut w, KeyCode::Char('a'));
        assert!(text(&mut w, 90, 14).contains("Switch it on first"));
        // Nor by a key that was meant for something else.
        w.focused();
        for k in ['h', 'o', 'y'] {
            assert_eq!(press(&mut w, KeyCode::Char(k)), AppEffect::None);
        }
        assert!(!dir.path().join("config.toml").exists());
        w.calm = Calm::starts(Instant::now() - 2 * Calm::TIME);
        press(&mut w, KeyCode::Char('h'));
        assert!(text(&mut w, 90, 12).contains("Open it to the network"));
        press(&mut w, KeyCode::Char('n'));
        press(&mut w, KeyCode::Char('o'));
        assert!(text(&mut w, 90, 12).contains("Switch remote access on?"));
        let e = press(&mut w, KeyCode::Char('y'));
        assert_eq!(e, AppEffect::Command("config.reload".into()));
        let kept = std::fs::read_to_string(dir.path().join("config.toml")).expect("config");
        assert_eq!(kept.trim(), "[web]\nenabled = true");
    }

    #[test]
    fn a_device_is_added_changed_and_signed_out() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (web, mut w) = window(dir.path());
        w.page = Page::Rights { of: None, at: 1 };
        insta::assert_snapshot!("rights", text(&mut w, 70, 10));
        press(&mut w, KeyCode::Down);
        press(&mut w, KeyCode::Enter);
        let shown = text(&mut w, 70, 40);
        let code = shown.split("Code: ").nth(1).expect("a code");
        let code = code[..9].to_owned();
        assert!(shown.contains("The device may: everything"), "{shown}");
        // Used: the window says by whom, and the code is off the screen.
        let signed = lock(&web.0.doors).sign_in(&code, [127, 0, 0, 1].into(), "iPhone, Safari", 30);
        let (device, _) = signed.expect("signed in");
        let shown = text(&mut w, 70, 14);
        assert!(!shown.contains(&code), "{shown}");
        insta::assert_snapshot!("device", shown);
        // Less from now on.
        press(&mut w, KeyCode::Enter);
        press(&mut w, KeyCode::Up);
        press(&mut w, KeyCode::Up);
        press(&mut w, KeyCode::Enter);
        assert_eq!(web.view().devices[0].0.rights, Rights::Look);
        press(&mut w, KeyCode::Char('x'));
        assert!(text(&mut w, 70, 10).contains("Sign iPhone, Safari out?"));
        press(&mut w, KeyCode::Char('n'));
        assert_eq!(web.view().devices.len(), 1);
        press(&mut w, KeyCode::Char('x'));
        press(&mut w, KeyCode::Char('y'));
        assert!(web.view().devices.is_empty(), "{}", device.id);
        // A code that nobody used goes with the page that shows it.
        w.page = Page::Rights { of: None, at: 0 };
        press(&mut w, KeyCode::Enter);
        assert!(web.code_until().is_some());
        press(&mut w, KeyCode::Esc);
        assert!(web.code_until().is_none());
    }

    #[test]
    fn what_tailscale_says_is_read() {
        let status = br#"{"BackendState":"Running","Self":{"DNSName":"box.tail12.ts.net."}}"#;
        let serve = br#"{"Web":{"box:443":{"Handlers":{"/":{"Proxy":"http://127.0.0.1:8722"}}}}}"#;
        let read = |p| read_tailscale(status, serve, p).expect("read");
        assert_eq!(read(8722).name, "box.tail12.ts.net");
        assert!(read(8722).serves);
        assert!(!read(872).serves);
        assert_eq!(read_tailscale(br#"{"Self":{"DNSName":""}}"#, b"", 1), None);
        assert_eq!(
            read_tailscale(br#"{"Self":{"DNSName":"a/../b"}}"#, b"", 1),
            None
        );
        assert_eq!(read_tailscale(b"not running", b"", 1), None);
    }
}
