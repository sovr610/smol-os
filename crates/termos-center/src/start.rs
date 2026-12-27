// SPDX-License-Identifier: GPL-3.0-or-later
//! The start page (`start.open`, "AI: get started", D-153): the ways to an
//! AI agent, for somebody who has none yet. An agent CLI, an API key for
//! TermOS's own agent, or a model on this computer; each to the end, where
//! the agent opens in this window's place, with what was typed for one
//! before.
//!
//! A page is a [`Sheet`]: lines, made anew for each draw and each key, so
//! that the choices a key moves through are those on the screen. Everything
//! slow is a [`Setup`] call on a thread of its own; an answer nobody waits
//! for any more is dropped. A key is kept in a [`SecretString`] while it is
//! typed and shown as dots.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use ratatui_core::buffer::Buffer;
use ratatui_core::layout::Rect as TuiRect;
use secrecy::{ExposeSecret as _, SecretString};
use termos_core::agents::LOCAL_MODEL;
use termos_core::app::{App, AppEffect, AppWaker};
use termos_core::config::models::{AGENT_CONTEXT, tokens};
use termos_core::input::{KeyCode, KeyEvent, Mods, MouseButton, MouseEvent, MouseKind};
use termos_core::trust::visible;
use termos_models::catalog::Plan;
use termos_render::cell::{Attrs, Style};
use termos_render::icons::Icon;
use termos_render::theme::Theme;

use crate::app::{Ui, fit, width};
use crate::downloads::{Download, Downloads, State, Watch};
use crate::start_data::{
    Checked, Cli, CliState, Configured, Machine, Needs, Offer, Room, SERVICES, Saved, Setup,
    Standing, Target, addresses, is_open, of_service, size,
};

/// The shortest passphrase the secrets file takes from the user.
const PASSPHRASE: usize = 8;
/// At most so many dots stand for what is typed hidden: how long it is, is
/// nobody's business either.
const DOTS: usize = 12;
const TOO_LARGE: &str = "That model is too large for this computer.";
const GONE: &str = "The model is not here any more.";
/// The room for a stranger's words: a licence, a file's name.
const THEIRS: u16 = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Page {
    Home,
    Clis,
    Services,
    /// The address of a server of the user's own.
    Address,
    Key,
    Passphrase,
    /// Where the key is now.
    Stored,
    Local,
    Find,
    /// One model of the Hub.
    Model,
    Download,
}

impl Page {
    /// The keys go into a line there.
    fn has_field(self) -> bool {
        matches!(
            self,
            Page::Address | Page::Key | Page::Passphrase | Page::Find
        )
    }

    /// Its choices have numbers.
    fn is_numbered(self) -> bool {
        matches!(self, Page::Home | Page::Services)
    }
}

/// What a choice or a click does.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Button {
    Go(Page),
    /// A CLI's next step, and each of them.
    Next(usize),
    Install(usize),
    SignIn(usize),
    KeyFor(usize),
    OpenCli(usize),
    LookAgain,
    /// TermOS's agent, with this provider.
    OpenAgent(String),
    /// Asks for this one's key.
    KeyOf(Target),
    Search,
    /// What Enter does where one types.
    Continue,
    Back,
    Url(String),
    UseModel(String),
    /// Codex CLI on this model.
    CodexOn(String),
    Offer(usize),
    Download,
    Yes,
    No,
    Stop,
    GoOn,
    UseDownload,
    /// The agent, with the provider that was just stored.
    UseStored,
}

/// An answer from a thread.
enum Done {
    Providers(Vec<Configured>),
    Clis(Vec<Cli>),
    Machine(Box<Machine>),
    Checked(Result<(Checked, Needs), String>),
    Opened(Result<(), String>),
    Saved(Result<Saved, String>),
    LookedAt(usize, usize),
    Found(Result<Vec<Offer>, String>),
    Room(Room),
    Started(Result<(), String>),
    /// The provider and the model to begin with.
    Local(Result<(String, String), String>),
    /// The model Codex CLI is to use.
    ForCodex(Option<String>),
}

/// Where a thread's answer goes, and whether it is still wanted.
struct Answer {
    /// `None`: news of the computer, always welcome.
    asked: Option<u64>,
    latest: Arc<AtomicU64>,
    to: Sender<(Option<u64>, Done)>,
    waker: Arc<Mutex<Option<AppWaker>>>,
}

impl Answer {
    fn send(&self, done: Done) {
        let _ = self.to.send((self.asked, done));
        if let Some(w) = self.waker.lock().ok().and_then(|w| w.clone()) {
            w.wake();
        }
    }

    fn is_wanted(&self) -> bool {
        self.asked
            .is_none_or(|a| a == self.latest.load(Ordering::Relaxed))
    }
}

/// The start page.
pub struct StartPage {
    setup: Arc<dyn Setup>,
    downloads: Downloads,
    /// The folder the agent works in.
    dir: Option<PathBuf>,
    /// The way here, each page with the choice on it.
    pages: Vec<(Page, usize)>,
    /// The user asked for Codex CLI on a model on this computer: what they
    /// choose is for that.
    for_codex: bool,
    /// What was typed for an agent before there was one.
    first: Option<String>,
    providers: Vec<Configured>,
    clis: Option<Vec<Cli>>,
    machine: Option<Machine>,
    target: Option<Target>,
    address: String,
    key: SecretString,
    /// The key did not work: what is typed next is another one.
    refused: bool,
    passphrase: SecretString,
    /// A new passphrase, to compare with the second one.
    again: Option<SecretString>,
    needs: Needs,
    checked: Option<Checked>,
    stored: Option<Saved>,
    query: String,
    /// What the offers were searched for.
    searched: Option<String>,
    offers: Vec<Offer>,
    offer: Option<Offer>,
    /// The download takes more than half of the free disk: a question.
    much: Option<Room>,
    /// What is being waited for, in words; nothing else can be done
    /// meanwhile.
    waiting: Option<String>,
    /// It cannot be taken back: a key is being stored.
    saving: bool,
    latest: Arc<AtomicU64>,
    problem: Option<String>,
    note: Option<String>,
    /// What the desktop is to do, and since when.
    effects: VecDeque<(Instant, AppEffect)>,
    to: Sender<(Option<u64>, Done)>,
    from: Receiver<(Option<u64>, Done)>,
    waker: Arc<Mutex<Option<AppWaker>>>,
    watch: Option<Watch>,
    /// The download was done at the last look.
    was_done: bool,
    /// The first line on the screen, and whether it goes with the choice.
    top: usize,
    follow: bool,
    width: u16,
    buttons: Vec<(TuiRect, Button)>,
}

impl std::fmt::Debug for StartPage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StartPage")
            .field("page", &self.page())
            .finish_non_exhaustive()
    }
}

/// What a line is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tone {
    Plain,
    Muted,
    Title,
    Chosen,
    Good,
    Problem,
}

#[derive(Debug, Default)]
struct Line {
    text: Vec<(String, Tone)>,
    /// A click anywhere on it.
    whole: Option<Button>,
    buttons: Vec<(String, Button)>,
    meter: Option<(f64, String)>,
}

impl Line {
    fn is_blank(&self) -> bool {
        self.text.iter().all(|(t, _)| t.is_empty())
            && self.buttons.is_empty()
            && self.meter.is_none()
    }
}

/// The lines of a page, and what can be chosen on it.
struct Sheet {
    width: u16,
    lines: Vec<Line>,
    /// Each choice, and its lines.
    choices: Vec<(Button, std::ops::Range<usize>)>,
    /// The line one types in.
    field: Option<usize>,
    chosen: usize,
    numbered: bool,
}

/// `text` in lines of `room` columns, broken between words.
fn wrap(text: &str, room: u16) -> Vec<String> {
    let room = room.max(8);
    let mut out = Vec::new();
    let mut line = String::new();
    for word in text.split_whitespace() {
        let mut word = word.to_owned();
        if !line.is_empty() && width(&line) + 1 + width(&word) > room {
            out.push(std::mem::take(&mut line));
        }
        // An address longer than the line.
        while width(&word) > room {
            let mut cut = word.len();
            let mut used = 0;
            for (i, c) in word.char_indices() {
                used += width(c.encode_utf8(&mut [0; 4]));
                if used > room {
                    cut = i;
                    break;
                }
            }
            let rest = word.split_off(cut.max(1));
            out.push(std::mem::replace(&mut word, rest));
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(&word);
    }
    out.push(line);
    out
}

impl Sheet {
    fn new(width: u16, chosen: usize, numbered: bool) -> Self {
        Self {
            width,
            lines: Vec::new(),
            choices: Vec::new(),
            field: None,
            chosen,
            numbered,
        }
    }

    fn gap(&mut self) {
        if self.lines.last().is_some_and(|l| !l.is_blank()) {
            self.lines.push(Line::default());
        }
    }

    fn say(&mut self, text: &str, tone: Tone) {
        for l in wrap(text, self.width) {
            self.lines.push(Line {
                text: vec![(l, tone)],
                ..Line::default()
            });
        }
    }

    fn title(&mut self, text: &str) {
        self.say(text, Tone::Title);
    }

    /// One of the things to choose from: its name, and below it what it is.
    fn choice(&mut self, button: Button, name: &str, about: &str) {
        let n = self.choices.len();
        let is_it = n == self.chosen;
        let from = self.lines.len();
        // Said by the arrow as well as by the colour.
        let mark = if is_it { "▸ " } else { "  " };
        let number = if self.numbered {
            format!("{} ", n + 1)
        } else {
            String::new()
        };
        let indent = usize::from(width(mark) + width(&number));
        let room = self
            .width
            .saturating_sub(u16::try_from(indent).unwrap_or(0));
        let tone = if is_it { Tone::Chosen } else { Tone::Plain };
        for (i, l) in wrap(name, room).into_iter().enumerate() {
            let lead = if i == 0 {
                format!("{mark}{number}")
            } else {
                " ".repeat(indent)
            };
            self.lines.push(Line {
                text: vec![(lead + &l, tone)],
                whole: Some(button.clone()),
                ..Line::default()
            });
        }
        for l in wrap(about, room) {
            if !l.is_empty() {
                self.lines.push(Line {
                    text: vec![(" ".repeat(indent) + &l, Tone::Muted)],
                    whole: Some(button.clone()),
                    ..Line::default()
                });
            }
        }
        self.choices.push((button, from..self.lines.len()));
    }

    /// Buttons side by side, on as many lines as they need.
    fn buttons(&mut self, indent: u16, buttons: Vec<(String, Button)>) {
        let lead = " ".repeat(usize::from(indent));
        let mut row = Vec::new();
        let mut used = indent;
        for (label, b) in buttons {
            let w = width(&label) + 3;
            if !row.is_empty() && used + w > self.width + 1 {
                self.lines.push(Line {
                    text: vec![(lead.clone(), Tone::Plain)],
                    buttons: std::mem::take(&mut row),
                    ..Line::default()
                });
                used = indent;
            }
            used += w;
            row.push((label, b));
        }
        if !row.is_empty() {
            self.lines.push(Line {
                text: vec![(lead, Tone::Plain)],
                buttons: row,
                ..Line::default()
            });
        }
    }

    /// A line to type in: the end of `text`, as dots where nobody may read it.
    fn field(&mut self, label: &str, text: &str, hidden: bool) {
        let shown = if hidden {
            "•".repeat(text.chars().count().min(DOTS))
        } else {
            text.to_owned()
        };
        let label = format!("{label}: ");
        let room = self.width.saturating_sub(width(&label) + 1);
        let mut from = 0;
        for (i, _) in shown.char_indices() {
            from = i;
            if width(&shown[i..]) <= room {
                break;
            }
        }
        self.field = Some(self.lines.len());
        self.lines.push(Line {
            text: vec![
                (label, Tone::Title),
                (format!("{}▏", &shown[from..]), Tone::Plain),
            ],
            ..Line::default()
        });
    }
}

/// The CLI that only the user types into, with an account and no key (D-156).
const BY_HAND: &str = "antigravity";

/// The makers of each CLI, and what one needs for it.
fn about_cli(name: &str) -> &'static str {
    match name {
        "claude" => "By Anthropic. For a paid Claude plan, or an account that pays by use.",
        "codex" => "By OpenAI. For a ChatGPT plan, or an account that pays by use.",
        "gemini" => {
            "By Google. For an API key from Google AI Studio (press k), or a company's Gemini Code \
             Assist licence. Personal Google accounts have moved to Antigravity CLI."
        }
        BY_HAND => {
            "By Google, for a Google account; its plans set the limits. You type there yourself."
        }
        _ => "",
    }
}

fn no_secret() -> SecretString {
    SecretString::from(String::new())
}

fn edited(s: &SecretString, change: impl FnOnce(&mut String)) -> SecretString {
    let mut text = s.expose_secret().to_owned();
    change(&mut text);
    SecretString::from(text)
}

impl StartPage {
    /// The page, for an agent that is to work in `dir`.
    pub fn open(setup: Arc<dyn Setup>, downloads: Downloads, dir: Option<PathBuf>) -> Self {
        let (to, from) = channel();
        let page = Self {
            setup,
            downloads,
            dir,
            pages: vec![(Page::Home, 0)],
            for_codex: false,
            first: None,
            providers: Vec::new(),
            clis: None,
            machine: None,
            target: None,
            address: String::new(),
            key: no_secret(),
            refused: false,
            passphrase: no_secret(),
            again: None,
            needs: Needs::Nothing,
            checked: None,
            stored: None,
            query: String::new(),
            searched: None,
            offers: Vec::new(),
            offer: None,
            much: None,
            waiting: None,
            saving: false,
            latest: Arc::new(AtomicU64::new(0)),
            problem: None,
            note: None,
            effects: VecDeque::new(),
            to,
            from,
            waker: Arc::new(Mutex::new(None)),
            watch: None,
            was_done: false,
            top: 0,
            follow: true,
            width: 70,
            buttons: Vec::new(),
        };
        page.look_at_providers();
        page
    }

    /// The same at the models on this computer, for Codex CLI (D-160): there
    /// is none yet, or more than one.
    pub fn for_codex(mut self) -> Self {
        self.for_codex = true;
        self.go(Page::Local);
        self
    }

    fn page(&self) -> Page {
        self.pages.last().map_or(Page::Home, |(p, _)| *p)
    }

    fn chosen(&self) -> usize {
        self.pages.last().map_or(0, |(_, c)| *c)
    }

    fn choose(&mut self, n: usize) {
        if let Some((_, c)) = self.pages.last_mut() {
            *c = n;
        }
        self.follow = true;
    }

    // ----- work on threads ----------------------------------------------

    fn answer(&self, asked: Option<u64>) -> Answer {
        Answer {
            asked,
            latest: Arc::clone(&self.latest),
            to: self.to.clone(),
            waker: Arc::clone(&self.waker),
        }
    }

    fn spawn(&self, answer: Answer, work: impl FnOnce(&dyn Setup, &Answer) + Send + 'static) {
        let setup = Arc::clone(&self.setup);
        let spawned = std::thread::Builder::new()
            .name("start-page".into())
            .spawn(move || work(setup.as_ref(), &answer));
        if let Err(e) = spawned {
            tracing::warn!("the start page cannot start a thread: {e}");
        }
    }

    /// News of the computer. Nobody waits for it.
    fn look(&self, look: impl FnOnce(&dyn Setup) -> Done + Send + 'static) {
        self.spawn(self.answer(None), |s, a| a.send(look(s)));
    }

    /// Something the user waits for, said as `what`.
    fn ask(&mut self, what: String, work: impl FnOnce(&dyn Setup, &Answer) + Send + 'static) {
        let asked = self.latest.fetch_add(1, Ordering::Relaxed) + 1;
        self.waiting = Some(what);
        self.problem = None;
        self.note = None;
        self.spawn(self.answer(Some(asked)), work);
    }

    /// Nobody waits any more.
    fn give_up(&mut self) {
        self.latest.fetch_add(1, Ordering::Relaxed);
        self.waiting = None;
    }

    fn take_done(&mut self) {
        while let Ok((asked, done)) = self.from.try_recv() {
            let late = asked.is_some_and(|a| a != self.latest.load(Ordering::Relaxed));
            if late {
                continue;
            }
            if asked.is_some() && !matches!(done, Done::LookedAt(..)) {
                self.waiting = None;
            }
            self.took(done);
        }
        let done = self.downloads.now().is_some_and(|d| d.state == State::Done);
        if done && !self.was_done {
            self.look_at_machine();
        }
        self.was_done = done;
    }

    fn took(&mut self, done: Done) {
        match done {
            Done::Providers(p) => self.providers = p,
            Done::Clis(c) => self.clis = Some(c),
            Done::Machine(m) => self.machine = Some(*m),
            Done::Checked(Ok((checked, needs))) => {
                self.checked = Some(checked);
                self.needs = needs;
                if needs == Needs::Nothing {
                    self.save();
                } else {
                    self.go(Page::Passphrase);
                }
            }
            Done::Opened(went) => {
                self.saving = false;
                self.passphrase = no_secret();
                self.again = None;
                if went.is_ok() || self.needs == Needs::NewPassphrase {
                    // The file is there now, whoever made it: asked once more
                    // for a new one, nobody could answer.
                    self.pages.pop();
                }
                match went {
                    Ok(()) => self.save(),
                    Err(e) => self.problem = Some(e),
                }
            }
            Done::Saved(Ok(saved)) => {
                self.saving = false;
                // The desktop has to know the provider before the next window.
                self.then(AppEffect::Command("config.reload".into()));
                let keyed = !self.key.expose_secret().is_empty();
                self.key = no_secret();
                if keyed {
                    // Where it is has to be read, not seen in passing.
                    self.stored = Some(saved);
                    self.pages.truncate(1);
                    self.go(Page::Stored);
                } else {
                    self.then(AppEffect::Notify(saved.said));
                    self.open_agent(&saved.provider, saved.model.as_deref());
                }
            }
            Done::Checked(Err(e)) => {
                self.refused = true;
                self.problem = Some(e);
            }
            Done::Saved(Err(e)) => {
                self.saving = false;
                self.problem = Some(e);
            }
            Done::LookedAt(n, of) => {
                self.waiting = Some(format!("Looking which fit this computer: {n} of {of}"));
            }
            Done::Found(Ok(offers)) => {
                self.offers = offers;
                self.choose(0);
            }
            Done::Found(Err(e)) => {
                self.searched = None;
                self.problem = Some(e);
            }
            Done::Room(room) => {
                if !room.is_there() {
                    self.problem = Some(format!(
                        "There is not enough room on the disk: it takes {}, and {} are free.",
                        size(room.need),
                        size(room.free.unwrap_or(0))
                    ));
                } else if room.is_much() {
                    self.much = Some(room);
                } else {
                    self.download();
                }
            }
            Done::Started(Ok(())) => {
                // Back from there leads to the models of this computer.
                self.pages
                    .retain(|(p, _)| matches!(p, Page::Home | Page::Local));
                self.go(Page::Download);
            }
            Done::Started(Err(e)) => self.problem = Some(e),
            Done::Local(Ok((provider, model))) => self.open_agent(&provider, Some(&model)),
            Done::Local(Err(e)) => self.problem = Some(e),
            Done::ForCodex(Some(model)) => self.open_codex(&model),
            Done::ForCodex(None) => self.problem = Some(GONE.into()),
        }
        self.follow = true;
    }

    // ----- where the ways lead ------------------------------------------

    fn then(&mut self, effect: AppEffect) {
        self.effects.push_back((Instant::now(), effect));
    }

    fn instead(&mut self, command: String) {
        self.then(AppEffect::Instead {
            command,
            dir: self.dir.clone(),
            first: self.first.clone(),
        });
    }

    /// TermOS's agent in this window's place.
    fn open_agent(&mut self, provider: &str, model: Option<&str>) {
        let model = model.map(|m| format!(" {m}")).unwrap_or_default();
        self.instead(format!("agent.with {provider}{model}"));
    }

    /// Codex CLI on the model, in this window's place.
    fn open_codex(&mut self, model: &str) {
        self.instead(format!("agent.external codex@{LOCAL_MODEL}{model}"));
    }

    /// What keeps Codex from working with the model `id`. It says so itself,
    /// too, but in a window that has taken this one's place.
    fn not_for_codex(&self, id: &str) -> Option<String> {
        let mut models = self.machine.iter().flat_map(|m| &m.models);
        let f = models.find(|m| m.id == id)?.fitness;
        if !f.fits() {
            return Some(TOO_LARGE.into());
        }
        if !f.tools {
            return Some(
                "That model was not made to use tools, and Codex works with nothing else.".into(),
            );
        }
        (f.context < AGENT_CONTEXT).then(|| {
            format!(
                "That model would get {} of context here. Codex needs {}, better 32K. TermOS's own \
                 agent makes do with less.",
                tokens(f.context),
                tokens(AGENT_CONTEXT)
            )
        })
    }

    fn look_at_providers(&self) {
        self.look(|s| Done::Providers(s.providers()));
    }

    fn look_at_clis(&self) {
        self.look(|s| Done::Clis(s.clis()));
    }

    fn look_at_machine(&self) {
        self.look(|s| Done::Machine(Box::new(s.machine())));
    }

    fn go(&mut self, page: Page) {
        self.problem = None;
        self.note = None;
        self.much = None;
        self.top = 0;
        self.follow = true;
        self.pages.push((page, 0));
        match page {
            Page::Clis => self.look_at_clis(),
            // For the first page: there is one more now.
            Page::Stored => self.look_at_providers(),
            Page::Local => self.look_at_machine(),
            Page::Find if self.searched.is_none() => self.search(),
            _ => {}
        }
    }

    /// One step back; from the first page, the window closes.
    fn back(&mut self) -> AppEffect {
        self.problem = None;
        self.note = None;
        self.follow = true;
        if self.saving {
            return AppEffect::None;
        }
        if self.waiting.is_some() {
            self.give_up();
            if self.offers.is_empty() {
                // Nobody knows what the search would have found.
                self.searched = None;
            }
            return AppEffect::Redraw;
        }
        if self.much.take().is_some() {
            return AppEffect::Redraw;
        }
        if self.pages.len() <= 1 {
            return AppEffect::Close;
        }
        // What was typed there and is nobody's business.
        match self.page() {
            Page::Key => self.key = no_secret(),
            Page::Passphrase => {
                self.passphrase = no_secret();
                self.again = None;
            }
            _ => {}
        }
        self.pages.pop();
        self.top = 0;
        AppEffect::Redraw
    }

    /// To another choice: what was said of the last one is read.
    fn move_to(&mut self, n: usize) -> AppEffect {
        self.problem = None;
        self.note = None;
        self.choose(n);
        AppEffect::Redraw
    }

    fn scroll(&mut self, by: isize) -> AppEffect {
        self.follow = false;
        self.top = self.top.saturating_add_signed(by);
        AppEffect::Redraw
    }

    fn command(&mut self, command: String, note: &str) -> AppEffect {
        self.note = Some(note.to_owned());
        AppEffect::Command(command)
    }

    fn cli(&self, n: usize) -> Option<&Cli> {
        self.clis.as_ref()?.get(n)
    }

    fn cli_does(&mut self, n: usize, what: &Button) -> AppEffect {
        let Some(cli) = self.cli(n).cloned() else {
            return AppEffect::None;
        };
        let Cli {
            name,
            title,
            account,
            state,
        } = cli;
        if state == CliState::Unsupported {
            self.problem = Some(format!("There is no {title} for this computer."));
            return AppEffect::Redraw;
        }
        let missing = state == CliState::Missing;
        match what {
            Button::KeyFor(_) if name == BY_HAND => {
                self.note = Some(format!(
                    "{title} is used with a Google account here. A key works in Gemini CLI."
                ));
                AppEffect::Redraw
            }
            Button::Install(_) if missing => self.command(
                format!("agent.install {name}"),
                "The installation runs in a window of its own. Once it is done, close that: the next \
                 step is then here.",
            ),
            Button::Install(_) => {
                self.note = Some(format!("{title} is installed already."));
                AppEffect::Redraw
            }
            _ if missing => {
                self.problem = Some(format!("Install {title} first."));
                AppEffect::Redraw
            }
            Button::SignIn(_) => self.command(
                format!("account.sign-in {name} {account}"),
                "The sign-in runs in a window of its own. Once it is done, close that: the next step \
                 is then here.",
            ),
            Button::KeyFor(_) => self.command(
                format!("account.key {name} {account}"),
                "The key is asked for in a window of its own.",
            ),
            _ => {
                self.instead(format!("agent.external {name}"));
                AppEffect::Redraw
            }
        }
    }

    /// To the page that takes the key for `target`.
    fn ask_key(&mut self, target: Target) {
        self.target = Some(target);
        self.key = no_secret();
        self.refused = false;
        self.go(Page::Key);
    }

    fn check(&mut self) {
        let Some(target) = self.target.clone() else {
            return;
        };
        let key = edited(&self.key, |k| *k = k.trim().to_owned());
        let empty = key.expose_secret().is_empty();
        if empty && !matches!(target, Target::Server(_)) {
            self.problem = Some("Paste or type the key first.".into());
            return;
        }
        if key
            .expose_secret()
            .contains(|c: char| !c.is_ascii_graphic())
        {
            self.problem = Some(
                "A key is one word of plain letters, digits and signs. Copy it again, best with the \
                 copy button beside it."
                    .into(),
            );
            self.key = no_secret();
            return;
        }
        let key = (!empty).then_some(key);
        self.ask(format!("Asking {}", target.title()), move |s, a| {
            let checked = s.check(&target, key.as_ref());
            // Nothing is stored for who has gone back meanwhile.
            if a.is_wanted() {
                let needs = if key.is_some() {
                    s.store_needs()
                } else {
                    Needs::Nothing
                };
                a.send(Done::Checked(checked.map(|c| (c, needs))));
            }
        });
    }

    fn save(&mut self) {
        let Some(checked) = self.checked.clone() else {
            return;
        };
        let key = edited(&self.key, |k| *k = k.trim().to_owned());
        let key = (!key.expose_secret().is_empty()).then_some(key);
        self.saving = true;
        self.ask("Storing the key".into(), move |s, a| {
            a.send(Done::Saved(s.save(&checked, key)));
        });
    }

    fn passphrase_typed(&mut self) {
        let typed = std::mem::replace(&mut self.passphrase, no_secret());
        let needs = self.needs;
        if typed.expose_secret().is_empty() {
            self.problem = Some("Type the passphrase first.".into());
            return;
        }
        if needs == Needs::NewPassphrase {
            let Some(once) = self.again.take() else {
                if typed.expose_secret().chars().count() < PASSPHRASE {
                    self.problem = Some(format!("Use at least {PASSPHRASE} characters."));
                    return;
                }
                self.problem = None;
                self.again = Some(typed);
                return;
            };
            if once.expose_secret() != typed.expose_secret() {
                self.problem = Some("The two were not the same. Choose one again.".into());
                return;
            }
        }
        self.saving = true;
        self.ask("Opening the file with the keys".into(), move |s, a| {
            a.send(Done::Opened(s.open_store(needs, typed)));
        });
    }

    fn search(&mut self) {
        let query = self.query.trim().to_owned();
        self.searched = Some(query.clone());
        self.offers.clear();
        self.ask("Asking the Hugging Face Hub".into(), move |s, a| {
            let looked_at = |n, of| {
                a.send(Done::LookedAt(n, of));
                a.is_wanted()
            };
            a.send(Done::Found(s.search(&query, &looked_at)));
        });
    }

    fn download(&mut self) {
        self.much = None;
        if let Some(offer) = &self.offer {
            let plan = Arc::clone(&offer.plan);
            self.fetch(plan);
        }
    }

    fn use_model(&mut self, id: impl FnOnce(&dyn Setup) -> Option<String> + Send + 'static) {
        self.ask("Getting it ready".into(), move |s, a| {
            let went = id(s)
                .ok_or_else(|| GONE.to_owned())
                .and_then(|id| Ok((s.local_provider()?, id)));
            a.send(Done::Local(went));
        });
    }

    fn press(&mut self, button: Button) -> AppEffect {
        // Something is being asked: only the way back is open, and another
        // search.
        let other = self.searched.as_deref() != Some(self.query.trim());
        let find = self.page() == Page::Find;
        let search = find && other && matches!(button, Button::Search | Button::Continue);
        if self.waiting.is_some() && button != Button::Back && !search {
            return AppEffect::None;
        }
        self.problem = None;
        self.note = None;
        match button {
            Button::Go(page) => self.go(page),
            Button::Back | Button::No => return self.back(),
            Button::Next(n) => {
                self.choose(n);
                let next = match self.cli(n).map(|c| &c.state) {
                    Some(CliState::Missing) => Button::Install(n),
                    // Signing in to it helps few: see [`about_cli`].
                    Some(CliState::SignedOut)
                        if self.cli(n).is_some_and(|c| c.name == "gemini") =>
                    {
                        Button::KeyFor(n)
                    }
                    Some(CliState::SignedOut) => Button::SignIn(n),
                    _ => Button::OpenCli(n),
                };
                return self.cli_does(n, &next);
            }
            Button::Install(n) | Button::SignIn(n) | Button::KeyFor(n) | Button::OpenCli(n) => {
                self.choose(n);
                return self.cli_does(n, &button);
            }
            Button::LookAgain => {
                self.clis = None;
                self.look_at_clis();
            }
            Button::OpenAgent(provider) => self.open_agent(&provider, None),
            Button::KeyOf(target) => self.ask_key(target),
            Button::Search => self.search(),
            Button::Continue => self.proceed(),
            Button::Url(url) => return AppEffect::OpenUrl(url),
            Button::UseModel(id) => {
                let models = self.machine.iter().flat_map(|m| &m.models);
                if models.clone().any(|m| m.id == id && !m.fitness.fits()) {
                    self.problem = Some(TOO_LARGE.into());
                } else {
                    self.use_model(|_| Some(id));
                }
            }
            Button::CodexOn(id) => match self.not_for_codex(&id) {
                Some(why) => self.problem = Some(why),
                None => self.open_codex(&id),
            },
            Button::Offer(n) => {
                if let Some(o) = self.offers.get(n) {
                    self.offer = Some(o.clone());
                    self.go(Page::Model);
                }
            }
            Button::Download => {
                if let Some(o) = &self.offer {
                    let plan = Arc::clone(&o.plan);
                    self.ask("Looking at the disk".into(), move |s, a| {
                        a.send(Done::Room(s.room(&plan)));
                    });
                }
            }
            Button::Yes => self.download(),
            Button::Stop => self.downloads.stop(),
            Button::GoOn => {
                if let Some(d) = self.downloads.now() {
                    self.fetch(d.plan);
                }
            }
            Button::UseStored => {
                if let Some(s) = self.stored.clone() {
                    self.open_agent(&s.provider, s.model.as_deref());
                }
            }
            Button::UseDownload => match self.downloads.now() {
                Some(d) if self.for_codex => {
                    self.ask("Getting it ready".into(), move |s, a| {
                        a.send(Done::ForCodex(s.id_of(&d.plan)));
                    });
                }
                Some(d) => self.use_model(move |s| s.id_of(&d.plan)),
                None => {}
            },
        }
        AppEffect::Redraw
    }

    /// The download, from where an earlier one ended.
    fn fetch(&mut self, plan: Arc<Plan>) {
        self.ask("Starting the download".into(), move |s, a| {
            a.send(Done::Started(s.download(&plan)));
        });
    }

    /// Enter where one types.
    fn proceed(&mut self) {
        match self.page() {
            Page::Address => {
                if addresses(&self.address).is_empty() {
                    self.problem = Some("Type the server's address, like localhost:11434.".into());
                } else {
                    self.ask_key(Target::Server(self.address.trim().to_owned()));
                }
            }
            Page::Key => self.check(),
            Page::Passphrase => self.passphrase_typed(),
            Page::Find => {
                if self.searched.as_deref() == Some(self.query.trim()) && !self.offers.is_empty() {
                    let _ = self.press(Button::Offer(self.chosen()));
                } else {
                    self.search();
                }
            }
            _ => {}
        }
    }

    /// Changes what is typed.
    fn typing(&mut self, change: impl FnOnce(&mut String)) -> AppEffect {
        if self.waiting.is_some() && self.page() != Page::Find {
            return AppEffect::None;
        }
        self.problem = None;
        match self.page() {
            Page::Address => change(&mut self.address),
            Page::Key => {
                if std::mem::take(&mut self.refused) {
                    self.key = no_secret();
                }
                self.key = edited(&self.key, change);
            }
            Page::Passphrase => self.passphrase = edited(&self.passphrase, change),
            Page::Find => change(&mut self.query),
            _ => return AppEffect::None,
        }
        AppEffect::Redraw
    }

    // ----- what is on the pages -----------------------------------------

    fn sheet(&self, width: u16) -> Sheet {
        let page = self.page();
        let mut s = Sheet::new(width, self.chosen(), page.is_numbered());
        match page {
            Page::Home => self.home(&mut s),
            Page::Clis => self.clis(&mut s),
            Page::Services => self.services(&mut s),
            Page::Address => self.address(&mut s),
            Page::Key => self.key(&mut s),
            Page::Passphrase => self.passphrase(&mut s),
            Page::Stored => self.stored(&mut s),
            Page::Local => self.local(&mut s),
            Page::Find => self.find(&mut s),
            Page::Model => self.model(&mut s),
            Page::Download => self.downloading(&mut s),
        }
        s
    }

    /// What went wrong, what to do now, and what is being waited for.
    fn news(&self, s: &mut Sheet) {
        if let Some(p) = &self.problem {
            s.gap();
            s.say(&format!("! {p}"), Tone::Problem);
        }
        if let Some(n) = &self.note {
            s.gap();
            s.say(n, Tone::Good);
        }
        if let Some(w) = &self.waiting {
            s.gap();
            s.say(&format!("{w}…"), Tone::Good);
        }
    }

    fn home(&self, s: &mut Sheet) {
        s.title("Three ways to an AI agent");
        s.gap();
        s.say(
            "An AI agent is a program you talk to. It answers questions, and in a project it can read \
             files, change them and run commands, when you allow it.",
            Tone::Plain,
        );
        if self.first.is_some() {
            s.gap();
            s.say(
                "Your message is kept: it goes to the agent you choose here.",
                Tone::Good,
            );
        }
        for p in &self.providers {
            let wrong = match p.state {
                Standing::NoKey => {
                    format!("! The key for {} is missing: choose “An API key”.", p.name)
                }
                Standing::Gone => format!(
                    "! Your settings name {} for new conversations, but there is no provider of \
                     that name.",
                    p.name
                ),
                Standing::Ready | Standing::NoModel => continue,
            };
            s.gap();
            s.say(&wrong, Tone::Problem);
        }
        s.gap();
        s.choice(
            Button::Go(Page::Clis),
            "Claude Code, Codex, Gemini or Antigravity",
            "For a plan or an account you have with Anthropic, OpenAI or Google. TermOS installs the \
             program, and you sign in there.",
        );
        s.gap();
        s.choice(
            Button::Go(Page::Services),
            "An API key",
            "For TermOS's own agent. A key is a password for programs; you pay the company for what \
             you use.",
        );
        s.gap();
        s.choice(
            Button::Go(Page::Local),
            "A model on this computer",
            "Free, and nothing you write leaves this computer. It is a large download, and the \
             answers are slower and weaker.",
        );
        for p in self.providers.iter().filter(|p| p.is_ready()) {
            s.gap();
            s.choice(
                Button::OpenAgent(p.name.clone()),
                "Open TermOS's agent",
                &format!("Set up already, with {}.", p.name),
            );
        }
        if let Some(d) = self.downloads.now().filter(|d| d.state != State::Done) {
            s.gap();
            s.choice(
                Button::Go(Page::Download),
                "The download",
                &format!("{}: {}", d.plan.repo, how_far(&d)),
            );
        }
        self.news(s);
        s.gap();
        s.say(
            "With the first two, what you write and the files the agent reads go to that company.",
            Tone::Muted,
        );
    }

    fn clis(&self, s: &mut Sheet) {
        s.title("Claude Code, Codex, Gemini or Antigravity");
        s.gap();
        let Some(clis) = &self.clis else {
            s.say("Looking what is installed…", Tone::Muted);
            return;
        };
        for (n, c) in clis.iter().enumerate() {
            let state = match &c.state {
                CliState::Unsupported => "there is none for this computer".to_owned(),
                CliState::Missing => "not installed".to_owned(),
                CliState::SignedOut => "installed, not signed in".to_owned(),
                CliState::SignedIn(who) if who.is_empty() => "signed in".to_owned(),
                CliState::SignedIn(who) => format!("signed in: {who}"),
                CliState::Unknown => "installed".to_owned(),
            };
            s.choice(
                Button::Next(n),
                &format!("{} · {state}", c.title),
                about_cli(c.name),
            );
            let there = !matches!(c.state, CliState::Missing | CliState::Unsupported);
            let mut buttons = Vec::new();
            if c.state == CliState::Missing {
                buttons.push(("Install  i".to_owned(), Button::Install(n)));
            }
            if there {
                buttons.push(("Open  o".to_owned(), Button::OpenCli(n)));
                buttons.push(("Sign in  s".to_owned(), Button::SignIn(n)));
                if c.name != BY_HAND {
                    buttons.push(("API key  k".to_owned(), Button::KeyFor(n)));
                }
            }
            s.buttons(2, buttons);
            s.gap();
        }
        s.buttons(
            0,
            vec![
                ("Look again  r".to_owned(), Button::LookAgain),
                ("Back  Esc".to_owned(), Button::Back),
            ],
        );
        self.news(s);
    }

    fn services(&self, s: &mut Sheet) {
        s.title("An API key");
        s.gap();
        s.say(
            "Whose key is it? With no key yet, choose a company: the next page says where to get one.",
            Tone::Plain,
        );
        s.gap();
        let missing = "In your settings already, but its key is missing.";
        let services = SERVICES.each_ref().map(|s| of_service(&self.providers, s));
        for p in &self.providers {
            let listed_below = services.iter().flatten().any(|q| q.name == p.name);
            if p.state == Standing::NoKey && !listed_below {
                s.choice(
                    Button::KeyOf(Target::Configured(p.clone())),
                    &p.name,
                    &format!("{missing} At {}.", p.address),
                );
            }
        }
        for (service, there) in SERVICES.iter().zip(services) {
            let about = match there {
                Some(p) if p.state == Standing::NoKey => missing.to_owned(),
                Some(p) => format!(
                    "Set up already, as {}. A new key takes the place of the old one.",
                    p.name
                ),
                None => String::new(),
            };
            s.choice(
                Button::KeyOf(Target::Service(service)),
                service.title,
                &about,
            );
        }
        s.choice(
            Button::Go(Page::Address),
            "Another server",
            "One of your own or your company's: Ollama, LM Studio, vLLM and others that speak OpenAI's \
             API.",
        );
        s.gap();
        s.buttons(0, only_back());
        self.news(s);
    }

    fn address(&self, s: &mut Sheet) {
        s.title("Another server");
        s.gap();
        s.say(
            "Its address, like localhost:11434 or https://ai.example.com/v1.",
            Tone::Plain,
        );
        s.gap();
        s.field("Address", &self.address, false);
        s.gap();
        s.buttons(0, go_and_back("Go on"));
        self.news(s);
    }

    fn key(&self, s: &mut Sheet) {
        let Some(target) = &self.target else { return };
        // Whom the key goes to.
        let mut asked = target.title();
        let mut address = None;
        match target {
            Target::Service(service) => {
                s.title(&format!("An API key from {}", service.title));
                s.gap();
                s.say(
                    &format!(
                        "Sign in at {}, make a key there and copy it. Then paste it here.",
                        service.keys_at
                    ),
                    Tone::Plain,
                );
                s.buttons(
                    0,
                    vec![(
                        "Open that page  Ctrl+O".to_owned(),
                        Button::Url(service.keys_at.to_owned()),
                    )],
                );
            }
            Target::Server(typed) => {
                s.title(typed);
                s.gap();
                s.say(
                    "Its key, if it wants one. Without one, just press Enter.",
                    Tone::Plain,
                );
                address = addresses(typed).into_iter().next();
            }
            Target::Configured(own) => {
                s.title(&format!("The key for {}", own.name));
                s.gap();
                s.say(
                    &format!(
                        "Your settings have {} at {}, but not its key. Paste it here.",
                        own.name, own.address
                    ),
                    Tone::Plain,
                );
                asked = &own.address;
                address = Some(own.address.clone());
            }
        }
        if address.is_some_and(|a| is_open(&a)) {
            s.gap();
            s.say(
                "! The way there is not encrypted: others in the network could read the key and what \
                 you write.",
                Tone::Problem,
            );
        }
        s.gap();
        s.field("Key", self.key.expose_secret(), true);
        s.gap();
        s.buttons(0, go_and_back("Check and store"));
        self.news(s);
        s.gap();
        s.say(
            &format!(
                "TermOS asks {asked} for its list of models with it. Only a key that works is stored: \
                 in this computer's keyring, or in a file locked with a passphrase. Never in your \
                 settings."
            ),
            Tone::Muted,
        );
    }

    fn passphrase(&self, s: &mut Sheet) {
        if self.needs == Needs::NewPassphrase {
            s.title("A passphrase for your keys");
            s.gap();
            s.say(
                "The key works. This computer has no keyring that TermOS can use, so TermOS keeps keys \
                 in a file of its own, locked with a passphrase that you choose. You type it once each \
                 time TermOS has started. Nobody can open the file \
                 without it, so write it down.",
                Tone::Plain,
            );
        } else {
            s.title("The passphrase of your keys");
            s.gap();
            s.say(
                "The key works. To store it, TermOS opens the file with your keys.",
                Tone::Plain,
            );
        }
        s.gap();
        let label = match (self.needs, &self.again) {
            (Needs::NewPassphrase, None) => "New passphrase",
            (Needs::NewPassphrase, Some(_)) => "The same again",
            _ => "Passphrase",
        };
        s.field(label, self.passphrase.expose_secret(), true);
        s.gap();
        s.buttons(0, go_and_back("Go on"));
        self.news(s);
    }

    fn stored(&self, s: &mut Sheet) {
        s.title("The key works");
        s.gap();
        if let Some(saved) = &self.stored {
            s.say(&saved.said, Tone::Plain);
        }
        s.gap();
        s.buttons(
            0,
            vec![
                ("Talk to the agent  Enter".to_owned(), Button::UseStored),
                ("Back  Esc".to_owned(), Button::Back),
            ],
        );
        self.news(s);
    }

    fn local(&self, s: &mut Sheet) {
        s.title("A model on this computer");
        s.gap();
        let Some(m) = &self.machine else {
            s.say("Looking at this computer…", Tone::Muted);
            return;
        };
        s.say(&m.has, Tone::Plain);
        s.say(&m.good_for, Tone::Plain);
        s.gap();
        if self.for_codex {
            let ask = if m.models.is_empty() {
                "Codex needs a model. There is none on this computer yet."
            } else {
                "Which model is Codex to use?"
            };
            s.say(ask, Tone::Good);
            s.gap();
        }
        if !m.models.is_empty() {
            s.say("Here already:", Tone::Plain);
            for (n, d) in m.models.iter().enumerate() {
                let (own, codex) = (
                    Button::UseModel(d.id.clone()),
                    Button::CodexOn(d.id.clone()),
                );
                let about = format!("{} · {}", size(d.size), d.fitness.words());
                let buttons = if self.for_codex {
                    s.choice(codex.clone(), &d.id, &about);
                    vec![
                        ("Codex  Enter".to_owned(), codex),
                        ("TermOS's agent  t".to_owned(), own),
                    ]
                } else {
                    s.choice(own.clone(), &d.id, &about);
                    vec![
                        ("TermOS's agent  Enter".to_owned(), own),
                        ("Codex  c".to_owned(), codex),
                    ]
                };
                // Without Codex there is nothing to choose between.
                if s.chosen == n && (m.codex || self.for_codex) {
                    s.buttons(2, buttons);
                }
            }
            s.gap();
        }
        s.choice(
            Button::Go(Page::Find),
            "Find a model",
            "On the Hugging Face Hub, where they are published. The ones that fit this computer come \
             first.",
        );
        if let Some(d) = self.downloads.now().filter(|d| d.state != State::Done) {
            s.gap();
            s.choice(
                Button::Go(Page::Download),
                "The download",
                &format!("{}: {}", d.plan.repo, how_far(&d)),
            );
        }
        s.gap();
        s.buttons(0, only_back());
        self.news(s);
    }

    fn find(&self, s: &mut Sheet) {
        s.title("Find a model");
        s.gap();
        s.field("Search", &self.query, false);
        s.gap();
        let stale = self.searched.as_deref() != Some(self.query.trim());
        // Enter opens a model once there are some.
        let search = if stale || self.offers.is_empty() {
            "Search  Enter"
        } else {
            "Search"
        };
        s.buttons(
            0,
            vec![
                (search.to_owned(), Button::Search),
                ("Back  Esc".to_owned(), Button::Back),
            ],
        );
        s.gap();
        if self.waiting.is_none() {
            let text = match (&self.searched, self.offers.is_empty()) {
                (Some(q), true) if !stale && q.is_empty() => {
                    "The Hub names none that fits.".to_owned()
                }
                (Some(q), true) if !stale => format!("Nothing found for “{q}”."),
                (Some(q), false) if q.is_empty() => {
                    "The most downloaded ones that are not too large, the best for this computer \
                     first."
                        .to_owned()
                }
                (Some(q), false) => format!("For “{q}”, the best for this computer first."),
                _ => String::new(),
            };
            if !text.is_empty() {
                s.say(&text, Tone::Muted);
                s.gap();
            }
        }
        for (n, o) in self.offers.iter().enumerate() {
            s.choice(
                Button::Offer(n),
                &o.plan.repo,
                &format!("{} · {}", size(o.size), o.fitness.words()),
            );
        }
        self.news(s);
    }

    fn model(&self, s: &mut Sheet) {
        let Some(o) = &self.offer else { return };
        s.title(&o.plan.repo);
        s.gap();
        let theirs = |text: &str| fit(&visible(text), THEIRS);
        let licence = o.licence.as_deref().map(theirs);
        let licence = licence.unwrap_or_else(|| "not named on its page".to_owned());
        s.say(&format!("Download: {}", size(o.size)), Tone::Plain);
        s.say(&format!("Licence: {licence}"), Tone::Plain);
        s.say(&format!("Here: {}", o.fitness.words()), Tone::Plain);
        if o.fitness.fits() {
            s.say(
                &format!(
                    "Context: {} tokens, what it can keep in mind at once",
                    o.fitness.context
                ),
                Tone::Plain,
            );
        }
        if let termos_models::catalog::Kind::Gguf { file } = &o.plan.kind {
            s.say(&format!("File: {}", theirs(file)), Tone::Muted);
        }
        if o.gated {
            s.gap();
            s.say(
                "! Its owner gives the files only to people who asked for them on its page.",
                Tone::Problem,
            );
        }
        s.gap();
        if let Some(room) = self.much {
            s.say(
                &format!(
                    "It takes {} of the {} that are free on this disk. Download it all the same?",
                    size(room.need),
                    size(room.free.unwrap_or(0))
                ),
                Tone::Title,
            );
            s.buttons(
                0,
                vec![
                    ("Yes  y".to_owned(), Button::Yes),
                    ("No  n".to_owned(), Button::No),
                ],
            );
        } else {
            let mut buttons = Vec::new();
            if o.fitness.fits() {
                buttons.push(("Download  Enter".to_owned(), Button::Download));
            }
            let page = format!("https://huggingface.co/{}", o.plan.repo);
            buttons.push(("Its page  Ctrl+O".to_owned(), Button::Url(page)));
            buttons.push(("Back  Esc".to_owned(), Button::Back));
            s.buttons(0, buttons);
        }
        self.news(s);
    }

    fn downloading(&self, s: &mut Sheet) {
        let Some(d) = self.downloads.now() else {
            s.title("The download");
            s.gap();
            s.say("Nothing is being downloaded.", Tone::Plain);
            return;
        };
        s.title(&d.plan.repo);
        s.gap();
        let ratio = d.done as f64 / d.total.max(1) as f64;
        s.lines.push(Line {
            text: vec![(String::new(), Tone::Plain)],
            meter: Some((ratio, format!("{:.0}%", ratio * 100.0))),
            ..Line::default()
        });
        s.say(&how_far(&d), Tone::Plain);
        s.gap();
        let button = |l: &str, b| (l.to_owned(), b);
        match &d.state {
            State::Running => {
                s.say(
                    "You can close this window: the download goes on as long as TermOS runs, and TermOS \
                     says when it is done.",
                    Tone::Plain,
                );
                s.gap();
                s.buttons(
                    0,
                    vec![
                        button("Stop  s", Button::Stop),
                        button("Back  Esc", Button::Back),
                    ],
                );
            }
            State::Done => {
                s.say(
                    "The model is here. Its first answer takes a while: TermOS then gets llama.cpp, the \
                     program that runs it, and loads the model.",
                    Tone::Good,
                );
                s.gap();
                s.buttons(
                    0,
                    vec![
                        button("Talk to it  Enter", Button::UseDownload),
                        button("Back  Esc", Button::Back),
                    ],
                );
            }
            State::Stopped | State::Failed(_) => {
                if let State::Failed(why) = &d.state {
                    // It also stands behind the model's name, in a notice.
                    let mut why = why.clone();
                    if let Some(first) = why.get_mut(..1) {
                        first.make_ascii_uppercase();
                    }
                    s.say(&format!("! {why}."), Tone::Problem);
                    s.gap();
                }
                s.buttons(
                    0,
                    vec![
                        button("Go on  Enter", Button::GoOn),
                        button("Back  Esc", Button::Back),
                    ],
                );
            }
        }
        self.news(s);
    }

    /// The keys that matter here, as many as fit.
    fn hints(&self, room: u16) -> String {
        let back = if self.pages.len() > 1 {
            "Esc back"
        } else {
            "Esc close"
        };
        let all: &[&str] = match self.page() {
            _ if self.saving => &[],
            _ if self.waiting.is_some() => &["Esc stops waiting"],
            Page::Home | Page::Services => &[back, "↑↓ choose", "Enter opens"],
            Page::Clis => &[back, "↑↓ choose", "Enter: next step", "r looks again"],
            Page::Local => &[back, "↑↓ choose", "Enter opens"],
            Page::Address | Page::Key | Page::Passphrase => &[back, "Enter goes on"],
            Page::Find => &[back, "Enter searches or opens", "↑↓ choose"],
            Page::Model if self.much.is_some() => &["y yes", "n no"],
            Page::Model | Page::Download | Page::Stored => &[back],
        };
        let mut out = String::new();
        for h in all {
            let sep = if out.is_empty() { "" } else { " · " };
            if width(&out) + width(sep) + width(h) > room {
                break;
            }
            out.push_str(sep);
            out.push_str(h);
        }
        out
    }

    fn draw(&mut self, ui: &mut Ui<'_, Button>) {
        let area = ui.area;
        let inner = area.width.saturating_sub(2);
        self.width = inner;
        let sheet = self.sheet(inner);
        // The last line has the keys.
        let rows = usize::from(area.height.saturating_sub(1));
        let last = sheet.lines.len().saturating_sub(rows);
        if self.follow {
            let shown = match (sheet.field, sheet.choices.get(sheet.chosen)) {
                (_, Some((_, lines))) if self.page() != Page::Find || sheet.chosen > 0 => {
                    lines.clone()
                }
                (Some(f), _) => f..f + 1,
                _ => 0..0,
            };
            if self.problem.is_some() || self.waiting.is_some() || self.note.is_some() {
                // What has just been said is near the end.
                self.top = last;
            } else if shown.end > self.top + rows {
                self.top = shown.end - rows;
            } else if shown.start < self.top || shown.end <= rows {
                self.top = if shown.end <= rows { 0 } else { shown.start };
            }
        }
        self.top = self.top.min(last);
        for (i, line) in sheet.lines.iter().skip(self.top).take(rows).enumerate() {
            let y = area.y + u16::try_from(i).unwrap_or(u16::MAX);
            let mut x = area.x + 1;
            for (text, tone) in &line.text {
                let c = &ui.theme.colors;
                let style = match tone {
                    Tone::Plain => Style::new().fg(c.fg),
                    Tone::Muted => Style::new().fg(c.muted),
                    Tone::Title => Style::new().fg(c.accent).attrs(Attrs::BOLD),
                    Tone::Chosen => ui.theme.overlay_selected,
                    Tone::Good => Style::new().fg(c.accent),
                    Tone::Problem => Style::new().fg(c.error),
                };
                x = ui.text(x, y, text, style);
            }
            if let Some((ratio, value)) = &line.meter {
                let bar = TuiRect::new(area.x + 1, y, inner.min(60), 1);
                ui.meter(bar, "So far", *ratio, value);
            }
            if let Some(b) = &line.whole {
                ui.buttons
                    .push((TuiRect::new(area.x, y, area.width, 1), b.clone()));
            }
            for (label, b) in &line.buttons {
                x = ui.button(x, y, label, b.clone());
            }
        }
        let more = match (self.top > 0, self.top < last) {
            (true, true) => "↑↓ more · ",
            (false, true) => "↓ more · ",
            (true, false) => "↑ more · ",
            (false, false) => "",
        };
        let hints = self.hints(inner.saturating_sub(width(more)));
        let muted = ui.muted();
        ui.text(
            area.x + 1,
            area.bottom().saturating_sub(1),
            &format!("{more}{hints}"),
            muted,
        );
    }
}

fn go_and_back(go: &str) -> Vec<(String, Button)> {
    vec![
        (format!("{go}  Enter"), Button::Continue),
        ("Back  Esc".to_owned(), Button::Back),
    ]
}

fn only_back() -> Vec<(String, Button)> {
    vec![("Back  Esc".to_owned(), Button::Back)]
}

fn how_far(d: &Download) -> String {
    let so_far = format!("{} of {}", size(d.done), size(d.total));
    match &d.state {
        State::Running => so_far,
        State::Stopped => format!("stopped at {so_far}"),
        State::Failed(_) => format!("broke off at {so_far}"),
        State::Done => format!("done, {}", size(d.total)),
    }
}

impl App for StartPage {
    fn reopen(&self) -> Option<String> {
        Some("start.open".to_owned())
    }

    fn title(&self) -> String {
        "AI: get started".into()
    }

    fn icon(&self) -> Icon {
        Icon::Agent
    }

    fn folder(&self) -> Option<PathBuf> {
        self.dir.clone()
    }

    fn busy(&self) -> bool {
        self.waiting.is_some()
    }

    fn first_message(&mut self, text: &str) {
        self.first.get_or_insert_default().push_str(text);
    }

    fn unsent(&self) -> Option<String> {
        self.first.clone()
    }

    fn focused(&mut self) {
        // Back from the window where a CLI was installed or signed in.
        if self.page() == Page::Clis {
            self.note = None;
            self.look_at_clis();
        }
    }

    fn catch_up(&mut self) {
        self.take_done();
    }

    fn set_waker(&mut self, waker: AppWaker) {
        self.watch = Some(self.downloads.watch(waker.clone()));
        if let Ok(mut w) = self.waker.lock() {
            *w = Some(waker);
        }
    }

    fn deadline(&self) -> Option<Instant> {
        // What an answer leads to is done from the timer: only keys and
        // timers may do something to the desktop.
        self.effects.front().map(|(since, _)| *since)
    }

    fn on_timer(&mut self, _now: Instant) -> AppEffect {
        self.effects.pop_front().map_or(AppEffect::None, |(_, e)| e)
    }

    fn handle_key(&mut self, key: KeyEvent) -> AppEffect {
        self.take_done();
        let page = self.page();
        let sheet = self.sheet(self.width);
        let many = sheet.choices.len();
        let at = self.chosen().min(many.saturating_sub(1));
        match key.code {
            KeyCode::Esc => self.back(),
            KeyCode::Char('c') if key.mods == Mods::CTRL => self.back(),
            KeyCode::Char('o') if key.mods == Mods::CTRL => {
                let urls = sheet.lines.iter().flat_map(|l| &l.buttons);
                let url = urls.map(|(_, b)| b).find(|b| matches!(b, Button::Url(_)));
                url.cloned().map_or(AppEffect::None, |b| self.press(b))
            }
            KeyCode::Up | KeyCode::BackTab => self.move_to(at.saturating_sub(1)),
            KeyCode::Down | KeyCode::Tab => self.move_to((at + 1).min(many.saturating_sub(1))),
            KeyCode::PageUp => self.scroll(-10),
            KeyCode::PageDown => self.scroll(10),
            KeyCode::Enter if page.has_field() => self.press(Button::Continue),
            KeyCode::Enter => {
                let button = match page {
                    Page::Model if self.much.is_some() => None,
                    Page::Model => {
                        let fits = self.offer.as_ref().is_some_and(|o| o.fitness.fits());
                        fits.then_some(Button::Download)
                    }
                    Page::Stored => Some(Button::UseStored),
                    Page::Download => match self.downloads.now().map(|d| d.state) {
                        Some(State::Done) => Some(Button::UseDownload),
                        Some(State::Stopped | State::Failed(_)) => Some(Button::GoOn),
                        _ => None,
                    },
                    _ => sheet.choices.get(at).map(|(b, _)| b.clone()),
                };
                button.map_or(AppEffect::None, |b| self.press(b))
            }
            KeyCode::Backspace => self.typing(|t| {
                t.pop();
            }),
            KeyCode::Char('u') if key.mods == Mods::CTRL => self.typing(String::clear),
            KeyCode::Char(_) if !key.mods.is_empty() => AppEffect::None,
            KeyCode::Char(c) if page.has_field() => self.typing(|t| t.push(c)),
            KeyCode::Char(c) => {
                let digit = c.to_digit(10).and_then(|d| usize::try_from(d).ok());
                let button = match (page, c) {
                    (Page::Home, 'q') => return self.back(),
                    (Page::Clis, 'i') => Some(Button::Install(at)),
                    (Page::Clis, 's') => Some(Button::SignIn(at)),
                    (Page::Clis, 'k') => Some(Button::KeyFor(at)),
                    (Page::Clis, 'o') => Some(Button::OpenCli(at)),
                    (Page::Clis, 'r') => Some(Button::LookAgain),
                    (Page::Local, 'c' | 't') => {
                        let chosen = sheet.choices.get(at).map(|(b, _)| b.clone());
                        let codex =
                            self.for_codex || self.machine.as_ref().is_some_and(|m| m.codex);
                        match chosen {
                            Some(Button::UseModel(id) | Button::CodexOn(id)) if c == 't' => {
                                Some(Button::UseModel(id))
                            }
                            Some(Button::UseModel(id) | Button::CodexOn(id)) if codex => {
                                Some(Button::CodexOn(id))
                            }
                            _ => None,
                        }
                    }
                    (Page::Model, 'y') if self.much.is_some() => Some(Button::Yes),
                    (Page::Model, 'n') if self.much.is_some() => Some(Button::No),
                    (Page::Download, 's') => Some(Button::Stop),
                    _ if page.is_numbered() => digit
                        .and_then(|d| sheet.choices.get(d.checked_sub(1)?))
                        .map(|(b, _)| b.clone()),
                    _ => None,
                };
                button.map_or(AppEffect::None, |b| self.press(b))
            }
            _ => AppEffect::None,
        }
    }

    fn handle_paste(&mut self, text: &str) -> AppEffect {
        // A key that was copied with the end of its line.
        let line = text.trim_matches(['\r', '\n', ' ']);
        // Nobody sees behind the dots that there was one already.
        let whole = matches!(self.page(), Page::Key | Page::Passphrase);
        self.typing(|t| {
            if whole {
                t.clear();
            }
            t.push_str(line);
        })
    }

    fn handle_mouse(&mut self, event: MouseEvent) -> AppEffect {
        match event.kind {
            MouseKind::ScrollUp => self.scroll(-3),
            MouseKind::ScrollDown => self.scroll(3),
            MouseKind::Down(MouseButton::Left) => {
                let at = (event.x, event.y).into();
                let hit = self.buttons.iter().rev().find(|(r, _)| r.contains(at));
                let Some((_, button)) = hit.cloned() else {
                    return AppEffect::None;
                };
                let sheet = self.sheet(self.width);
                if let Some(n) = sheet.choices.iter().position(|(b, _)| *b == button) {
                    self.choose(n);
                }
                self.press(button)
            }
            _ => AppEffect::None,
        }
    }

    fn render(&mut self, area: TuiRect, buf: &mut Buffer, theme: &Theme) {
        self.take_done();
        if area.height < 4 || area.width < 16 {
            return;
        }
        let mut buttons = Vec::new();
        self.draw(&mut Ui {
            buf,
            theme,
            buttons: &mut buttons,
            area,
        });
        self.buttons = buttons;
    }
}

#[cfg(test)]
mod tests;
