// SPDX-License-Identifier: GPL-3.0-or-later
//! The agent window and the audit log viewer: in-process [`App`]s the
//! desktop opens through the [`AgentLauncher`] (ARCHITECTURE.md §9, §11).

mod question;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use ratatui_core::buffer::Buffer;
use ratatui_core::layout::Rect as TuiRect;
use ratatui_core::style::Style as TuiStyle;
use ratatui_core::text::{Line, Span};
use secrecy::SecretString;
use termos_core::agents::{Agents, Calm, Place, QuestionId};
use termos_core::app::{
    App, AppAttention, AppEffect, AppWaker, LaunchContext, LaunchKind, Launcher, tui_style,
};
use termos_core::input::{KeyCode, KeyEvent, Mods, MouseButton, MouseEvent, MouseKind};
use termos_render::cell::{Attrs, Style};
use termos_render::grid::{Grid, Rect};
use termos_render::theme::Theme;
use termos_term::VtBackend;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::agent::{self, Handle, Input, Item, Launch, Phase, SecretSlot, ToolState, View};
use crate::audit;
use crate::history::{self, Saved};
use crate::policy::Confinement;
use crate::tools::Preview;

// ---------------------------------------------------------------------
// The launcher

/// Opens agent windows and audit logs for the desktop.
pub struct AgentLauncher {
    /// The `termos` binary (the sandbox helper).
    helper: Option<PathBuf>,
    /// The server's config file.
    config_file: Option<PathBuf>,
    home: Option<PathBuf>,
    secrets: std::sync::OnceLock<Arc<SecretSlot>>,
    /// The command center's history (D-093), and the list of agents.
    journal: Option<Arc<termos_core::journal::Journal>>,
    list: Option<Agents>,
    turns: Option<termos_core::turns::TurnHook>,
    project: Option<Arc<dyn termos_core::rules::Source>>,
}

impl AgentLauncher {
    pub fn new(
        helper: Option<PathBuf>,
        config_file: Option<PathBuf>,
        home: Option<PathBuf>,
    ) -> Self {
        Self {
            helper,
            config_file,
            home,
            secrets: std::sync::OnceLock::new(),
            journal: None,
            list: None,
            turns: None,
            project: None,
        }
    }

    /// Where the rules and skills of the window's project come from (D-154).
    #[must_use]
    pub fn with_project(mut self, project: Arc<dyn termos_core::rules::Source>) -> Self {
        self.project = Some(project);
        self
    }

    /// Told where each turn begins and ends (D-141), also with `[agents] undo`
    /// off: a window stays open while that changes.
    #[must_use]
    pub fn with_turns(mut self, turns: termos_core::turns::TurnHook) -> Self {
        self.turns = Some(turns);
        self
    }

    /// Sessions record their usage and decisions in `journal` and list
    /// themselves in `list` while they run (the command center).
    #[must_use]
    pub fn with_center(
        mut self,
        journal: Arc<termos_core::journal::Journal>,
        list: Agents,
    ) -> Self {
        self.journal = Some(journal);
        self.list = Some(list);
        self
    }

    /// What TermOS's agent sessions share, for others that run them (the
    /// harness, D-100): the secrets slot (unlocked once for every window),
    /// the `termos` binary, the config file and the home folder.
    pub fn shared(
        &self,
        ctx: &LaunchContext<'_>,
    ) -> (
        Arc<SecretSlot>,
        Option<PathBuf>,
        Option<PathBuf>,
        Option<PathBuf>,
    ) {
        let secrets = self
            .secrets
            .get_or_init(|| {
                Arc::new(SecretSlot::new(
                    ctx.config.secrets.store,
                    ctx.paths.data_dir.clone(),
                ))
            })
            .clone();
        (
            secrets,
            self.helper.clone(),
            self.config_file.clone(),
            self.home.clone(),
        )
    }

    /// A new conversation with this provider, and this model or one that is
    /// asked for: what the user has just chosen (D-153).
    pub fn open_with(
        &self,
        provider: &str,
        model: Option<&str>,
        ctx: &LaunchContext<'_>,
    ) -> Result<Box<dyn App>, String> {
        let name = ctx.config.agents.default_profile.clone();
        let mut launch = self.launch(ctx, name.clone(), None);
        if let Some(p) = launch.agents.profiles.get_mut(&name)
            && p.provider.as_deref() != Some(provider)
        {
            // That model is another provider's.
            p.model = None;
        }
        launch.provider = Some(provider.to_owned());
        launch.model = model.map(str::to_owned);
        Ok(Box::new(
            AgentWindow::start(launch).map_err(|e| format!("cannot start the agent: {e}"))?,
        ))
    }

    fn launch(&self, ctx: &LaunchContext<'_>, profile: String, resume: Option<String>) -> Launch {
        let secrets = self
            .secrets
            .get_or_init(|| {
                Arc::new(SecretSlot::new(
                    ctx.config.secrets.store,
                    ctx.paths.data_dir.clone(),
                ))
            })
            .clone();
        Launch {
            agents: ctx.config.agents.clone(),
            secrets,
            paths: ctx.paths.clone(),
            profile,
            workspace: ctx
                .cwd
                .map(Path::to_owned)
                .or_else(|| self.home.clone())
                .unwrap_or_else(|| PathBuf::from(".")),
            resume,
            helper: self.helper.clone(),
            config_file: self.config_file.clone(),
            home: self.home.clone(),
            record_dir: ctx.config.record.folder(
                &self
                    .config_file
                    .clone()
                    .unwrap_or_else(|| ctx.paths.config_file()),
            ),
            journal: self.journal.clone(),
            list: self.list.clone(),
            provider: None,
            model: None,
            headless: crate::tools::Headless::Off,
            // It knows the settings of the moment.
            turns: self.turns.clone(),
            rules: self.project.clone(),
            skills: agent::own_skills(self.home.as_deref()),
        }
    }
}

/// `PROVIDER [MODEL]`. The user may have given a provider a name with
/// spaces in it.
fn chosen<'a>(
    arg: &'a str,
    agents: &termos_core::config::agents::AgentsConfig,
) -> (&'a str, Option<&'a str>) {
    let ends = |rest: &str| rest.is_empty() || rest.starts_with(' ');
    let known = agents.providers.keys();
    let at = known
        .filter(|n| arg.strip_prefix(n.as_str()).is_some_and(ends))
        .map(String::len)
        .max()
        .or_else(|| arg.find(' '))
        .unwrap_or(arg.len());
    let (provider, model) = arg.split_at(at);
    (provider, Some(model.trim()).filter(|m| !m.is_empty()))
}

impl Launcher for AgentLauncher {
    fn open(
        &self,
        kind: LaunchKind,
        arg: &str,
        ctx: &LaunchContext<'_>,
    ) -> Result<Box<dyn App>, String> {
        match kind {
            LaunchKind::Agent => {
                let profile = if arg.is_empty() {
                    ctx.config.agents.default_profile.clone()
                } else {
                    arg.to_owned()
                };
                let launch = self.launch(ctx, profile, None);
                Ok(Box::new(
                    AgentWindow::start(launch)
                        .map_err(|e| format!("cannot start the agent: {e}"))?,
                ))
            }
            LaunchKind::AgentWith => {
                let (provider, model) = chosen(arg.trim(), &ctx.config.agents);
                self.open_with(provider, model, ctx)
            }
            LaunchKind::AgentResume => {
                let launch = self.launch(ctx, ctx.config.agents.default_profile.clone(), None);
                if !ctx.config.agents.history {
                    return Err("conversations are not kept ([agents] history = false)".into());
                }
                if arg.is_empty() {
                    Ok(Box::new(AgentWindow::picker(launch)))
                } else {
                    let mut launch = launch;
                    launch.resume = Some(arg.to_owned());
                    Ok(Box::new(
                        AgentWindow::start(launch)
                            .map_err(|e| format!("cannot start the agent: {e}"))?,
                    ))
                }
            }
            LaunchKind::Audit => Ok(Box::new(AuditViewer::open(
                &audit::dir(&ctx.paths.state_dir),
                arg,
            ))),
            // The termos binary opens it (termos-center); an agent-only
            // launcher has none.
            LaunchKind::Center => Err("the command center is not part of this build".into()),
            LaunchKind::Usage => Err("the usage app is not part of this build".into()),
            LaunchKind::Start => Err("the start page is not part of this build".into()),
            LaunchKind::Harness => Err("the harness is not part of this build".into()),
            LaunchKind::Packages => Err("the package manager is not part of this build".into()),
            LaunchKind::Remote => Err("remote access is not part of this build".into()),
            LaunchKind::AgentDays => {
                Err("the list of what the agents did is not part of this build".into())
            }
            LaunchKind::WorktreeReview
            | LaunchKind::Review
            | LaunchKind::ReviewSince
            | LaunchKind::ReviewTurn => Err("reviews are not part of this build".into()),
            LaunchKind::Undo => Err("undo is not part of this build".into()),
            LaunchKind::HarnessBest | LaunchKind::Plans | LaunchKind::PlanShow => {
                Err("the harness is not part of this build".into())
            }
        }
    }
}

// ---------------------------------------------------------------------
// Text helpers

fn style(theme: &Theme, f: impl FnOnce(&Theme) -> Style) -> TuiStyle {
    tui_style(f(theme))
}

fn fg(
    theme: &Theme,
    pick: impl FnOnce(&termos_render::theme::ThemeColors) -> termos_render::color::Color,
) -> TuiStyle {
    tui_style(Style::new().fg(pick(&theme.colors)))
}

/// Word-wraps `text` to `width` columns; the first line starts with
/// `first`, the rest with `rest` (both as wide as each other).
fn wrap(
    text: &str,
    width: u16,
    st: TuiStyle,
    first: Span<'static>,
    rest: &str,
) -> Vec<Line<'static>> {
    let indent = first.content.width();
    let avail = usize::from(width).saturating_sub(indent).max(8);
    let mut out = Vec::new();
    let mut first_line = true;
    let mut push = |s: String, out: &mut Vec<Line<'static>>| {
        let lead = if first_line {
            first.clone()
        } else {
            Span::styled(rest.to_owned(), first.style)
        };
        first_line = false;
        out.push(Line::from(vec![lead, Span::styled(s, st)]));
    };
    for para in text.split('\n') {
        let mut line = String::new();
        let mut w = 0;
        for word in para.split_inclusive(' ') {
            let ww = word.width();
            if w + ww > avail && !line.is_empty() {
                push(std::mem::take(&mut line).trim_end().to_owned(), &mut out);
                w = 0;
            }
            if ww > avail {
                // A word longer than the line: cut it.
                for c in word.chars() {
                    let cw = c.width().unwrap_or(0);
                    if w + cw > avail {
                        push(std::mem::take(&mut line), &mut out);
                        w = 0;
                    }
                    line.push(c);
                    w += cw;
                }
            } else {
                line.push_str(word);
                w += ww;
            }
        }
        push(line.trim_end().to_owned(), &mut out);
    }
    out
}

/// A command's terminal as lines (trailing blank rows dropped).
fn term_lines(term: &termos_term::AlacrittyVt, width: u16, indent: u16) -> Vec<Line<'static>> {
    let (cols, rows) = term.size();
    let mut grid = Grid::new(cols, rows);
    term.render_into(&mut grid, Rect::new(0, 0, cols, rows));
    let mut lines = Vec::new();
    for y in 0..rows {
        let mut spans = vec![Span::raw(" ".repeat(usize::from(indent)))];
        let mut cur = String::new();
        let mut cur_style = None;
        let mut used = indent;
        for cell in grid.row(y) {
            if cell.is_continuation() {
                continue;
            }
            let w = u16::from(cell.width.max(1));
            if used + w > width {
                break;
            }
            used += w;
            let st = tui_style(cell.style);
            if cur_style != Some(st) && !cur.is_empty() {
                spans.push(Span::styled(
                    std::mem::take(&mut cur),
                    cur_style.unwrap_or_default(),
                ));
            }
            cur_style = Some(st);
            cur.push_str(cell.display_symbol());
        }
        if !cur.is_empty() {
            spans.push(Span::styled(cur, cur_style.unwrap_or_default()));
        }
        lines.push((grid.row_text(y).trim().is_empty(), Line::from(spans)));
    }
    while lines.last().is_some_and(|(blank, _)| *blank) {
        lines.pop();
    }
    lines.into_iter().map(|(_, l)| l).collect()
}

pub(crate) fn human(n: u64) -> String {
    match n {
        0..=999 => n.to_string(),
        1_000..=99_949 => format!("{:.1}k", n as f64 / 1e3),
        99_950..=999_499 => format!("{:.0}k", n as f64 / 1e3),
        _ => format!("{:.1}M", n as f64 / 1e6),
    }
}

fn put_line(buf: &mut Buffer, area: TuiRect, y: u16, line: &Line<'_>) {
    if y < area.height {
        buf.set_line(area.x, area.y + y, line, area.width);
    }
}

// ---------------------------------------------------------------------
// The input line

#[derive(Debug, Default, Clone)]
struct LineEdit {
    text: String,
    /// Byte offset, on a character boundary.
    cursor: usize,
}

impl LineEdit {
    fn insert(&mut self, s: &str) {
        // As terminals send the end of a line in a paste.
        let s = s.replace("\r\n", "\n").replace('\r', "\n");
        self.text.insert_str(self.cursor, &s);
        self.cursor += s.len();
    }

    fn take(&mut self) -> String {
        self.cursor = 0;
        std::mem::take(&mut self.text)
    }

    fn clear(&mut self) {
        self.take();
    }

    /// Handles an editing key; whether it was one.
    fn key(&mut self, k: KeyEvent) -> bool {
        let prev = |s: &str, i: usize| s[..i].chars().next_back().map_or(i, |c| i - c.len_utf8());
        let next = |s: &str, i: usize| s[i..].chars().next().map_or(i, |c| i + c.len_utf8());
        match k.code {
            KeyCode::Char(c) if !k.mods.intersects(Mods::CTRL | Mods::ALT | Mods::SUPER) => {
                self.insert(c.encode_utf8(&mut [0; 4]));
            }
            KeyCode::Enter if k.mods.contains(Mods::ALT) => self.insert("\n"),
            KeyCode::Char('j') if k.mods == Mods::CTRL => self.insert("\n"),
            KeyCode::Char('u') if k.mods == Mods::CTRL => self.clear(),
            KeyCode::Char('a') if k.mods == Mods::CTRL => self.cursor = 0,
            KeyCode::Char('e') if k.mods == Mods::CTRL => self.cursor = self.text.len(),
            KeyCode::Backspace => {
                let p = prev(&self.text, self.cursor);
                self.text.replace_range(p..self.cursor, "");
                self.cursor = p;
            }
            KeyCode::Delete => {
                let n = next(&self.text, self.cursor);
                self.text.replace_range(self.cursor..n, "");
            }
            KeyCode::Left => self.cursor = prev(&self.text, self.cursor),
            KeyCode::Right => self.cursor = next(&self.text, self.cursor),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.text.len(),
            _ => return false,
        }
        true
    }

    /// The visible part for `width` columns, and the cursor's column.
    fn view(&self, width: u16, masked: bool) -> (String, u16) {
        let shown = |text: &str| -> String {
            let one = |c| match c {
                _ if masked => '•',
                '\n' => '⏎',
                // A tab, in code.
                c if c.is_control() => ' ',
                c => c,
            };
            text.chars().map(one).collect()
        };
        let before = shown(&self.text[..self.cursor]).width();
        let shown = shown(&self.text);
        let width = usize::from(width.max(2)) - 1;
        let start = before.saturating_sub(width);
        let mut out = String::new();
        let mut col = 0;
        for c in shown.chars() {
            let w = c.width().unwrap_or(0);
            if col >= start && col + w - start <= width {
                out.push(c);
            }
            col += w;
        }
        (out, u16::try_from(before - start).unwrap_or(0))
    }
}

// ---------------------------------------------------------------------
// The agent window

/// An agent conversation in a window.
pub struct AgentWindow {
    handle: Option<Handle>,
    /// How it was started, or will be with a saved conversation picked from
    /// the list: for another conversation in this window.
    launch: Option<Launch>,
    saved: Vec<Saved>,
    input: LineEdit,
    /// A message for the prompt, once there is one ([`App::first_message`]).
    first: Option<String>,
    /// Lines scrolled up from the bottom of the transcript.
    scroll: u16,
    sel: usize,
    confirm_scroll: u16,
    /// The question on the screen: a key answers that one, not one that came
    /// since.
    asked: Option<QuestionId>,
    /// Since that question came up, or the keys to this window.
    calm: Calm,
    /// A key came too soon to answer it.
    hasty: bool,
    /// Something lies over a part of the window, of the question perhaps.
    covered: bool,
    /// What an MCP server asks, as far as it is answered.
    answer: Option<question::Draft>,
    /// The line takes the passphrase now, and nothing else.
    unlocks: bool,
    waker: Option<AppWaker>,
    place: Option<Place>,
    /// The transcript's height at the last draw (for paging).
    page: u16,
    /// Where a click leads to the start page, once it has failed.
    way_out: TuiRect,
}

/// The way on for a window that could not start.
const HOW_ELSE: &str = "Enter: other ways to an AI agent · Esc closes";

impl std::fmt::Debug for AgentWindow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AgentWindow")
    }
}

impl AgentWindow {
    /// A window running a new (or resumed) session.
    pub fn start(launch: Launch) -> std::io::Result<Self> {
        let handle = agent::start(launch.clone())?;
        Ok(Self::with_handle(Some(handle), Some(launch)))
    }

    /// A window listing saved conversations; Enter resumes one.
    pub fn picker(launch: Launch) -> Self {
        let mut w = Self::with_handle(None, None);
        w.saved = history::list(&history::dir(&launch.paths.state_dir));
        w.launch = Some(launch);
        w
    }

    /// A window showing an existing session (tests drive one directly).
    pub fn attach(handle: Handle) -> Self {
        Self::with_handle(Some(handle), None)
    }

    fn with_handle(handle: Option<Handle>, launch: Option<Launch>) -> Self {
        Self {
            handle,
            launch,
            saved: Vec::new(),
            input: LineEdit::default(),
            first: None,
            scroll: 0,
            sel: 0,
            confirm_scroll: 0,
            asked: None,
            calm: Calm::starts(Instant::now()),
            hasty: false,
            covered: false,
            answer: None,
            unlocks: false,
            waker: None,
            place: None,
            page: 10,
            way_out: TuiRect::default(),
        }
    }

    /// The start page in this window's place, with what was typed here.
    fn start_page(&mut self) -> AppEffect {
        if matches!(self.phase(), Some(Phase::PickModel { .. })) {
            // Not meant for the agent.
            self.input.clear();
        }
        let view = self.handle.as_ref().and_then(|h| h.view.lock().ok());
        let dir = view.map(|v| v.workspace.clone());
        let typed = self.first.take().unwrap_or_default() + &self.input.take();
        AppEffect::Instead {
            command: "start.open".into(),
            dir,
            first: (!typed.is_empty()).then_some(typed),
        }
    }

    /// What is on the line (tests).
    pub fn input(&self) -> &str {
        &self.input.text
    }

    fn phase(&self) -> Option<Phase> {
        let h = self.handle.as_ref()?;
        h.view.lock().ok().map(|v| v.phase.clone())
    }

    fn send(&self, input: Input) {
        if let Some(h) = &self.handle {
            h.send(input);
        }
    }

    /// The models matching what is typed.
    fn filtered_models(
        models: &[crate::provider::ModelInfo],
        filter: &str,
    ) -> Vec<crate::provider::ModelInfo> {
        let f = filter.to_lowercase();
        models
            .iter()
            .filter(|m| {
                f.is_empty()
                    || m.id.to_lowercase().contains(&f)
                    || m.name
                        .as_deref()
                        .is_some_and(|n| n.to_lowercase().contains(&f))
            })
            .cloned()
            .collect()
    }

    fn key_picker_saved(&mut self, k: KeyEvent) -> AppEffect {
        match k.code {
            KeyCode::Esc => AppEffect::Close,
            KeyCode::Up => {
                self.sel = self.sel.saturating_sub(1);
                AppEffect::Redraw
            }
            KeyCode::Down => {
                self.sel = (self.sel + 1).min(self.saved.len().saturating_sub(1));
                AppEffect::Redraw
            }
            KeyCode::Enter => {
                let (Some(s), Some(mut launch)) = (self.saved.get(self.sel), self.launch.clone())
                else {
                    return AppEffect::None;
                };
                launch.resume = Some(s.id.clone());
                launch.profile.clone_from(&s.profile);
                launch.workspace.clone_from(&s.workspace);
                self.start_with(launch)
            }
            _ => AppEffect::None,
        }
    }

    fn start_with(&mut self, launch: Launch) -> AppEffect {
        match agent::start(launch.clone()) {
            Ok(h) => {
                if let Some(w) = &self.waker {
                    h.set_waker(w.clone());
                }
                if let Some(p) = &self.place {
                    h.placed(p);
                }
                // The session before it ends.
                self.send(Input::Close);
                self.handle = Some(h);
                self.launch = Some(launch);
                (self.sel, self.scroll) = (0, 0);
                AppEffect::Redraw
            }
            Err(e) => AppEffect::Notify(format!("cannot start the agent: {e}")),
        }
    }

    /// A new conversation after one that is full, with the same provider and
    /// model. What the user said last did not get an answer: it is put on the
    /// line again.
    fn start_over(&mut self) -> Option<AppEffect> {
        let mut launch = self.launch.clone()?;
        let last = {
            let v = self.handle.as_ref()?.view.lock().ok()?;
            if !v.full {
                return None;
            }
            launch.resume = None;
            launch.profile.clone_from(&v.profile);
            launch.provider = Some(v.provider.clone());
            launch.model = Some(v.model.clone());
            launch.workspace.clone_from(&v.workspace);
            last_said(&v)
        };
        let effect = self.start_with(launch);
        if matches!(effect, AppEffect::Redraw)
            && let Some(text) = last
        {
            self.first_message(&text);
        }
        Some(effect)
    }

    /// The MCP server that wants the user to sign in.
    fn sign_in(&self) -> Option<String> {
        self.handle.as_ref()?.view.lock().ok()?.sign_in.clone()
    }

    /// The passphrase can be wanted in the middle of a conversation, after a
    /// sign-in to an MCP server. What was on the line is no part of it, and
    /// comes back afterwards.
    fn clear_for_passphrase(&mut self) {
        let unlocks = matches!(self.phase(), Some(Phase::NeedPassphrase { .. }));
        if unlocks != self.unlocks {
            self.unlocks = unlocks;
            let typed = self.input.take();
            if unlocks && !typed.is_empty() {
                self.first.get_or_insert_default().push_str(&typed);
            }
        }
        self.catch_up();
    }

    /// `false`: there is none, or all of it is in the window.
    fn scroll_question(&mut self, rows: isize) -> bool {
        self.answer.as_mut().is_some_and(|a| a.scroll(rows))
    }

    fn key_question(
        &mut self,
        shown: &agent::Shown,
        k: KeyEvent,
        calm: bool,
        cancel: bool,
    ) -> AppEffect {
        let answer = |answer| Input::Answer {
            question: shown.id,
            answer,
        };
        if cancel {
            self.answer = None;
            self.send(answer(crate::mcp::questions::Answer::Cancel));
            return AppEffect::Redraw;
        }
        let here = calm && !self.covered && self.asked == Some(shown.id);
        let Some(draft) = self.answer.as_mut().filter(|_| here) else {
            // Typed before it came up: a message, as it began.
            self.hasty = true;
            self.input.key(k);
            return AppEffect::Redraw;
        };
        self.hasty = false;
        match draft.key(&shown.ask, k) {
            question::Act::Nothing => AppEffect::None,
            question::Act::Redraw => AppEffect::Redraw,
            question::Act::Do(effect) => effect,
            question::Act::Answer(a) => {
                self.send(answer(a));
                AppEffect::Redraw
            }
        }
    }

    /// Whether a key can be the answer to `question`: the user has read it.
    fn may_answer(&self, question: QuestionId, calm: bool) -> bool {
        calm && !self.covered && self.asked == Some(question)
    }

    /// A key at a question that does not answer it: of a message that the user
    /// began before it came up. The rest of a word does not answer either.
    fn types_on(&mut self, k: KeyEvent, calm: bool) -> AppEffect {
        self.hasty = !calm || self.covered;
        self.calm = Calm::starts(Instant::now());
        self.input.key(k);
        AppEffect::Redraw
    }

    /// The question has its answer, a letter. Pressed too soon, it went to the
    /// message line, and is not the beginning of a message.
    fn has_answered(&mut self) {
        self.hasty = false;
        if self.input.text.chars().all(|c| "yna".contains(c)) {
            self.input.clear();
        }
    }

    /// What the user said last, on the line again and out of the conversation:
    /// it was too long to be answered.
    fn take_back(&mut self) -> Option<AppEffect> {
        let last = {
            let v = self.handle.as_ref()?.view.lock().ok()?;
            v.takes_back.then(|| last_said(&v))??
        };
        self.send(Input::TakeBack);
        self.input.insert(&last);
        Some(AppEffect::Redraw)
    }
}

/// What Ctrl+L does, before what the window says there otherwise.
fn sign_in_hint(view: &View) -> String {
    let server = view.sign_in.as_deref().unwrap_or_default();
    let more = if matches!(view.phase, Phase::Busy) {
        "Esc cancels"
    } else {
        "Enter sends"
    };
    format!("Ctrl+L signs in to {server} · {more}")
}

/// The sandbox in the header: a warning unless it holds all that it should,
/// whatever it is called.
fn sandbox_span(name: &str, held: Confinement, theme: &Theme) -> Span<'static> {
    let style = match held {
        Confinement::Full => fg(theme, |c| c.muted),
        Confinement::Partial | Confinement::None => fg(theme, |c| c.warn),
    };
    Span::styled(format!(" · {name}"), style)
}

fn last_said(v: &View) -> Option<String> {
    v.items.iter().rev().find_map(|i| match i {
        Item::User(text) => Some(text.clone()),
        _ => None,
    })
}

impl Drop for AgentWindow {
    fn drop(&mut self) {
        self.send(Input::Close);
    }
}

impl App for AgentWindow {
    fn icon(&self) -> termos_render::icons::Icon {
        termos_render::icons::Icon::Agent
    }

    fn busy(&self) -> bool {
        matches!(self.phase(), Some(Phase::Busy | Phase::Starting))
    }

    fn attention(&self) -> Option<AppAttention> {
        self.handle.as_ref()?.view.lock().ok()?.attention()
    }

    fn seen(&mut self) {
        if let Some(h) = &self.handle {
            h.seen();
        }
    }

    fn focused(&mut self) {
        self.calm = Calm::starts(Instant::now());
        // Perhaps they come from the window where they signed in.
        if self.sign_in().is_some() {
            self.send(Input::Look);
        }
    }

    fn covered(&mut self, covered: bool) {
        self.covered = covered;
    }

    fn placed(&mut self, place: &Place) {
        if let Some(h) = &self.handle {
            h.placed(place);
        }
        self.place = Some(place.clone());
    }

    fn works_in(&self) -> Option<PathBuf> {
        let v = self.handle.as_ref()?.view.lock().ok()?;
        // One that could not start works nowhere.
        (!matches!(v.phase, Phase::Failed(_))).then(|| v.workspace.clone())
    }

    fn said(&self) -> Option<std::sync::Arc<str>> {
        self.handle.as_ref()?.view.lock().ok()?.last_words()
    }

    fn title(&self) -> String {
        let Some(h) = &self.handle else {
            return "Agent: resume a conversation".into();
        };
        match h.view.lock() {
            Ok(v) if !v.model.is_empty() => format!("Agent · {} {}", v.provider, v.model),
            _ => "Agent".into(),
        }
    }

    fn set_waker(&mut self, waker: AppWaker) {
        if let Some(h) = &self.handle {
            h.set_waker(waker.clone());
        }
        self.waker = Some(waker);
    }

    fn handle_paste(&mut self, text: &str) -> AppEffect {
        self.clear_for_passphrase();
        let phase = self.phase();
        if matches!(phase, Some(Phase::Starting | Phase::UseRules { .. })) {
            // What the line will be for is not known yet.
            self.first_message(text);
            return AppEffect::Redraw;
        }
        let calm = self.calm.is_calm(Instant::now()) && !self.covered;
        let pasted = match (phase, &mut self.answer) {
            (Some(Phase::Question(q)), Some(a)) if calm && self.asked == Some(q.id) => {
                a.paste(text)
            }
            _ => false,
        };
        if !pasted {
            self.input.insert(text);
        }
        AppEffect::Redraw
    }

    fn drafting(&self) -> bool {
        self.first.is_some() || !self.input.text.is_empty()
    }

    fn unsent(&self) -> Option<String> {
        // What came for a prompt that never was. Not what is typed: that can
        // be a passphrase.
        self.first.clone()
    }

    fn first_message(&mut self, text: &str) {
        // Until it is ready the same line takes a passphrase or a model.
        self.first.get_or_insert_default().push_str(text);
        self.catch_up();
    }

    fn catch_up(&mut self) {
        if self.first.is_some() && matches!(self.phase(), Some(Phase::Ready)) {
            let text = self.first.take().unwrap_or_default();
            self.input.insert(&text);
        }
    }

    fn handle_mouse(&mut self, event: MouseEvent) -> AppEffect {
        match event.kind {
            MouseKind::Down(MouseButton::Left)
                if self.way_out.contains((event.x, event.y).into()) =>
            {
                self.start_page()
            }
            MouseKind::ScrollUp => {
                if !self.scroll_question(-3) {
                    self.scroll = self.scroll.saturating_add(3);
                }
                AppEffect::Redraw
            }
            MouseKind::ScrollDown => {
                if !self.scroll_question(3) {
                    self.scroll = self.scroll.saturating_sub(3);
                }
                AppEffect::Redraw
            }
            _ => AppEffect::None,
        }
    }

    fn handle_key(&mut self, k: KeyEvent) -> AppEffect {
        if self.handle.is_none() {
            return self.key_picker_saved(k);
        }
        self.clear_for_passphrase();
        let Some(phase) = self.phase() else {
            return AppEffect::None;
        };
        // What is typed when a question comes up was not meant for it.
        let calm = self.calm.key(Instant::now());
        // Scrolling works in every phase but confirmation. A question that
        // does not fit goes first.
        if !matches!(phase, Phase::Confirm(_)) {
            let rows = self.answer.as_ref().map_or(1, question::Draft::page);
            match k.code {
                KeyCode::PageUp if !self.scroll_question(-rows) => {
                    self.scroll = self.scroll.saturating_add(self.page.max(2) - 1);
                }
                KeyCode::PageDown if !self.scroll_question(rows) => {
                    self.scroll = self.scroll.saturating_sub(self.page.max(2) - 1);
                }
                _ => {}
            }
            if matches!(k.code, KeyCode::PageUp | KeyCode::PageDown) {
                return AppEffect::Redraw;
            }
        }
        let cancel = k == KeyEvent::plain(KeyCode::Esc) || k == KeyEvent::ctrl('c');
        if k == KeyEvent::ctrl('l')
            && matches!(phase, Phase::Ready | Phase::Busy)
            && let Some(server) = self.sign_in()
        {
            return AppEffect::Command(format!("mcp.login {server}"));
        }
        match phase {
            Phase::Question(shown) => self.key_question(&shown, k, calm, cancel),
            Phase::Confirm(p) => match k.code {
                KeyCode::Char(c @ ('y' | 'a' | 'n'))
                    if k.mods.is_empty()
                        && (c != 'a' || p.remember)
                        && self.may_answer(p.question.id(), calm) =>
                {
                    let question = p.question.id();
                    self.has_answered();
                    self.confirm_scroll = 0;
                    self.send(match c {
                        'n' => Input::Deny { question },
                        _ => Input::Approve {
                            question,
                            remember: c == 'a',
                        },
                    });
                    AppEffect::Redraw
                }
                KeyCode::Char('j' | 'k') if !self.may_answer(p.question.id(), calm) => {
                    self.types_on(k, calm)
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    self.confirm_scroll = self.confirm_scroll.saturating_add(1);
                    AppEffect::Redraw
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    self.confirm_scroll = self.confirm_scroll.saturating_sub(1);
                    AppEffect::Redraw
                }
                KeyCode::PageDown => {
                    self.confirm_scroll = self.confirm_scroll.saturating_add(10);
                    AppEffect::Redraw
                }
                KeyCode::PageUp => {
                    self.confirm_scroll = self.confirm_scroll.saturating_sub(10);
                    AppEffect::Redraw
                }
                _ if cancel => {
                    self.send(Input::Cancel);
                    AppEffect::Redraw
                }
                _ => self.types_on(k, calm),
            },
            Phase::Busy => {
                if cancel {
                    self.send(Input::Cancel);
                    return AppEffect::Redraw;
                }
                if self.input.key(k) {
                    AppEffect::Redraw
                } else {
                    AppEffect::None
                }
            }
            Phase::Failed(_) if k.code == KeyCode::Enter => self.start_page(),
            Phase::Failed(_) | Phase::Starting
                if cancel || k.code == KeyCode::Char('q') && matches!(phase, Phase::Failed(_)) =>
            {
                AppEffect::Close
            }
            Phase::NeedPassphrase { server, .. } => match k.code {
                KeyCode::Enter if !self.input.text.is_empty() => {
                    let p = SecretString::from(self.input.take());
                    self.send(Input::Passphrase(p));
                    AppEffect::Redraw
                }
                _ if cancel && server.is_some() => {
                    self.input.clear();
                    self.send(Input::WithoutServer);
                    AppEffect::Redraw
                }
                _ if cancel => AppEffect::Close,
                _ => {
                    if self.input.key(k) {
                        AppEffect::Redraw
                    } else {
                        AppEffect::None
                    }
                }
            },
            Phase::UseRules { question, .. } => match k.code {
                KeyCode::Char(c @ ('y' | 'n'))
                    if k.mods.is_empty() && self.may_answer(question, calm) =>
                {
                    self.has_answered();
                    let yes = c == 'y';
                    self.send(Input::UseRules { question, yes });
                    AppEffect::Redraw
                }
                _ if cancel => AppEffect::Close,
                _ => self.types_on(k, calm),
            },
            Phase::Summarise { question, .. } => match k.code {
                KeyCode::Char(c @ ('y' | 'n'))
                    if k.mods.is_empty() && self.may_answer(question, calm) =>
                {
                    self.has_answered();
                    let yes = c == 'y';
                    self.send(Input::Summarise { question, yes });
                    AppEffect::Redraw
                }
                _ if cancel => {
                    self.send(Input::Cancel);
                    AppEffect::Redraw
                }
                _ => self.types_on(k, calm),
            },
            Phase::PickProvider { names } => match k.code {
                KeyCode::Up => {
                    self.sel = self.sel.saturating_sub(1);
                    AppEffect::Redraw
                }
                KeyCode::Down => {
                    self.sel = (self.sel + 1).min(names.len().saturating_sub(1));
                    AppEffect::Redraw
                }
                KeyCode::Enter => {
                    if let Some(n) = names.get(self.sel) {
                        self.send(Input::Provider(n.clone()));
                        self.sel = 0;
                    }
                    AppEffect::Redraw
                }
                _ if cancel => AppEffect::Close,
                _ => AppEffect::None,
            },
            // A key that is refused, a server that is gone.
            Phase::PickModel { error: Some(_), .. } if k == KeyEvent::ctrl('o') => {
                self.start_page()
            }
            Phase::PickModel { models, .. } => {
                let shown = Self::filtered_models(&models, &self.input.text);
                match k.code {
                    KeyCode::Up => {
                        self.sel = self.sel.saturating_sub(1);
                        AppEffect::Redraw
                    }
                    KeyCode::Down => {
                        self.sel = (self.sel + 1).min(shown.len().saturating_sub(1));
                        AppEffect::Redraw
                    }
                    KeyCode::Enter => {
                        let pick = shown.get(self.sel).map(|m| m.id.clone()).or_else(|| {
                            let t = self.input.text.trim().to_owned();
                            (!t.is_empty()).then_some(t)
                        });
                        if let Some(m) = pick {
                            self.input.clear();
                            self.sel = 0;
                            self.send(Input::Model(m));
                        }
                        AppEffect::Redraw
                    }
                    _ if cancel => AppEffect::Close,
                    _ => {
                        if self.input.key(k) {
                            self.sel = 0;
                            AppEffect::Redraw
                        } else {
                            AppEffect::None
                        }
                    }
                }
            }
            Phase::Ready | Phase::Starting | Phase::Failed(_) => match k.code {
                KeyCode::Enter if !k.mods.contains(Mods::ALT) => {
                    if matches!(phase, Phase::Ready) && !self.input.text.trim().is_empty() {
                        let text = self.input.take();
                        self.scroll = 0;
                        let instead = match text.trim() {
                            "n" => self.start_over(),
                            "u" => self.take_back(),
                            _ => None,
                        };
                        if let Some(effect) = instead {
                            return effect;
                        }
                        self.send(Input::Send(text));
                    }
                    AppEffect::Redraw
                }
                _ if cancel && self.input.text.is_empty() => AppEffect::Close,
                _ if cancel => {
                    self.input.clear();
                    AppEffect::Redraw
                }
                _ => {
                    if self.input.key(k) {
                        AppEffect::Redraw
                    } else {
                        AppEffect::None
                    }
                }
            },
        }
    }

    fn render(&mut self, area: TuiRect, buf: &mut Buffer, theme: &Theme) {
        let before = self.asked.take();
        self.way_out = TuiRect::default();
        self.clear_for_passphrase();
        if !matches!(self.phase(), Some(Phase::Question(_))) {
            self.answer = None;
        }
        if area.width < 10 || area.height < 4 {
            return;
        }
        let inner = TuiRect::new(area.x + 1, area.y, area.width - 2, area.height);
        if self.handle.is_none() {
            self.render_saved(inner, buf, theme);
            return;
        }
        let Some(h) = self.handle.clone() else { return };
        let Ok(view) = h.view.lock() else { return };
        // Header.
        let mut head = vec![Span::styled(
            view.profile.clone(),
            style(theme, |t| t.overlay_muted.bold()),
        )];
        if !view.provider.is_empty() {
            head.push(Span::styled(
                format!(" · {}", view.provider),
                fg(theme, |c| c.muted),
            ));
        }
        if !view.model.is_empty() {
            head.push(Span::styled(
                format!(" {}", view.model),
                fg(theme, |c| c.accent),
            ));
        }
        let u = view.usage;
        if u.input + u.output + u.cache_read > 0 {
            let mut t = format!(" · {} in", human(u.input + u.cache_read + u.cache_write));
            if u.cache_read > 0 {
                t.push_str(&format!(" ({} cached)", human(u.cache_read)));
            }
            t.push_str(&format!(" / {} out", human(u.output)));
            head.push(Span::styled(t, fg(theme, |c| c.muted)));
        }
        if let Some(c) = view.cost {
            head.push(Span::styled(format!(" · ${c:.4}"), fg(theme, |c| c.muted)));
        }
        if !view.sandbox.is_empty() {
            head.push(sandbox_span(&view.sandbox, view.confinement, theme));
        }
        put_line(buf, inner, 0, &Line::from(head));
        // Bottom: status and input.
        let input_y = inner.height - 1;
        let status_y = inner.height - 2;
        let busy = matches!(view.phase, Phase::Busy | Phase::Starting);
        let (sign_in, without);
        let hint = match &view.phase {
            Phase::Ready if view.takes_back => {
                "n and Enter: a new conversation · u and Enter: take it back"
            }
            Phase::Ready if view.full => "n and Enter: a new conversation · Esc closes",
            Phase::Ready | Phase::Busy if view.sign_in.is_some() => {
                sign_in = sign_in_hint(&view);
                &sign_in
            }
            Phase::Ready => "Enter sends · Alt+Enter new line · PgUp/PgDn scroll · Esc closes",
            Phase::Busy => "Esc cancels",
            Phase::Confirm(_) | Phase::Summarise { .. } | Phase::Question(_) => "",
            Phase::NeedPassphrase {
                server: Some(s), ..
            } => {
                without = format!("Enter unlocks · Esc goes on without {s}");
                &without
            }
            Phase::NeedPassphrase { .. } => "Enter unlocks · Esc closes",
            Phase::PickModel { error: Some(_), .. } => {
                "type a model id · Enter · Ctrl+O: other ways to an AI agent"
            }
            Phase::PickModel { .. } => "type to filter, or a model id · ↑↓ · Enter picks",
            Phase::PickProvider { .. } => "↑↓ · Enter picks",
            Phase::UseRules { .. } => "Esc closes",
            Phase::Starting => "",
            Phase::Failed(_) => HOW_ELSE,
        };
        let mut status = vec![Span::styled("─ ".to_owned(), style(theme, |t| t.border))];
        if !view.status.is_empty() {
            status.push(Span::styled(
                format!("{} ", view.status),
                if busy {
                    fg(theme, |c| c.accent)
                } else {
                    fg(theme, |c| c.warn)
                },
            ));
        }
        status.push(Span::styled(
            hint.to_owned(),
            style(theme, |t| t.overlay_muted),
        ));
        // How full the model's window is, at the right end.
        let mut left = inner;
        let in_a_talk = matches!(
            view.phase,
            Phase::Ready
                | Phase::Busy
                | Phase::Confirm(_)
                | Phase::Summarise { .. }
                | Phase::Question(_)
        );
        if in_a_talk && let (Some(used), Some(window)) = (view.used, view.window) {
            let label = if inner.width < 60 { "" } else { "context " };
            let text = format!(" {label}{} / {}", human(used), human(window.into()));
            let full = used.saturating_mul(10) >= u64::from(window) * 8;
            let width = (text.width() as u16).min(inner.width);
            left.width -= width;
            let right = TuiRect::new(inner.x + left.width, inner.y, width, inner.height);
            let st = if full {
                fg(theme, |c| c.warn)
            } else {
                style(theme, |t| t.overlay_muted)
            };
            put_line(buf, right, status_y, &Line::from(Span::styled(text, st)));
        }
        if matches!(
            view.phase,
            Phase::Failed(_) | Phase::PickModel { error: Some(_), .. }
        ) {
            self.way_out = TuiRect::new(left.x, left.y + status_y, left.width, 1);
        }
        put_line(buf, left, status_y, &Line::from(status));
        let masked = matches!(view.phase, Phase::NeedPassphrase { .. });
        let prompt = if masked { "passphrase › " } else { "› " };
        let (text, _cursor) = self
            .input
            .view(inner.width.saturating_sub(prompt.width() as u16), masked);
        put_line(
            buf,
            inner,
            input_y,
            &Line::from(vec![
                Span::styled(prompt.to_owned(), fg(theme, |c| c.accent)),
                Span::styled(text, fg(theme, |c| c.fg)),
                Span::styled("▏".to_owned(), fg(theme, |c| c.accent)),
            ]),
        );
        // The middle.
        let mid = TuiRect::new(
            inner.x,
            inner.y + 1,
            inner.width,
            inner.height.saturating_sub(3),
        );
        match &view.phase {
            Phase::UseRules { what, question } => {
                self.asked = (!self.covered).then_some(*question);
                if self.asked != before {
                    self.calm = Calm::starts(Instant::now());
                    self.hasty = false;
                }
                draw_lines(buf, mid, &use_rules(what, self.hasty, mid.width, theme), 0);
            }
            Phase::Summarise {
                used,
                window,
                question,
            } => {
                self.asked = (!self.covered).then_some(*question);
                if self.asked != before {
                    self.calm = Calm::starts(Instant::now());
                    self.hasty = false;
                }
                let question = may_summarise(*used, *window, self.hasty, mid.width, theme);
                let height = u16::try_from(question.len()).unwrap_or(mid.height);
                let height = height.min(mid.height);
                let above = mid.height - height;
                let top = TuiRect::new(mid.x, mid.y, mid.width, above);
                let lines = transcript(&view, theme, mid.width);
                let max = u16::try_from(lines.len()).unwrap_or(u16::MAX);
                self.scroll = self.scroll.min(max.saturating_sub(above));
                draw_bottom(buf, top, &lines, self.scroll);
                let panel = TuiRect::new(mid.x, mid.y + above, mid.width, height);
                draw_lines(buf, panel, &question, 0);
            }
            Phase::Question(shown) => {
                self.asked = (!self.covered).then_some(shown.id);
                if self.asked != before {
                    self.calm = Calm::starts(Instant::now());
                    self.hasty = false;
                }
                let mut draft = question::Draft::of(self.answer.take(), shown);
                // Something of the conversation stays above it.
                let most = (mid.height * 4 / 5).max(8).min(mid.height);
                let room = TuiRect::new(mid.x, mid.y + mid.height - most, mid.width, most);
                let took = question::draw(buf, room, shown, &mut draft, self.hasty, theme);
                self.answer = Some(draft);
                let above = mid.height - took;
                let top = TuiRect::new(mid.x, mid.y, mid.width, above);
                let lines = transcript(&view, theme, mid.width);
                let max = u16::try_from(lines.len()).unwrap_or(u16::MAX);
                self.scroll = self.scroll.min(max.saturating_sub(above));
                draw_bottom(buf, top, &lines, self.scroll);
            }
            Phase::PickProvider { names } => {
                let mut lines = vec![Line::from(Span::styled(
                    "Pick a provider:".to_owned(),
                    style(theme, |t| t.overlay_title),
                ))];
                for (i, n) in names.iter().enumerate() {
                    let st = if i == self.sel {
                        style(theme, |t| t.overlay_selected)
                    } else {
                        fg(theme, |c| c.fg)
                    };
                    lines.push(Line::from(Span::styled(format!("  {n}"), st)));
                }
                draw_lines(buf, mid, &lines, 0);
            }
            Phase::PickModel { models, error } => {
                let shown = Self::filtered_models(models, &self.input.text);
                let mut lines = vec![Line::from(Span::styled(
                    format!(
                        "Pick a model from {} ({} listed):",
                        view.provider,
                        models.len()
                    ),
                    style(theme, |t| t.overlay_title),
                ))];
                if let Some(e) = error {
                    lines.extend(wrap(e, mid.width, fg(theme, |c| c.warn), Span::raw(""), ""));
                }
                let start = self
                    .sel
                    .saturating_sub(usize::from(mid.height.saturating_sub(4)));
                for (i, m) in shown.iter().enumerate().skip(start) {
                    let mut text = format!("  {}", m.id);
                    let mut extra = Vec::new();
                    if let Some(n) = &m.name {
                        extra.push(n.clone());
                    }
                    if let Some(c) = m.context {
                        extra.push(format!("{} context", human(c)));
                    }
                    if let Some(p) = m.price {
                        extra.push(format!("${}/${} per M", p.input, p.output));
                    }
                    if !extra.is_empty() {
                        text.push_str(&format!("  ({})", extra.join(", ")));
                    }
                    let st = if i == self.sel {
                        style(theme, |t| t.overlay_selected)
                    } else {
                        fg(theme, |c| c.fg)
                    };
                    lines.push(Line::from(Span::styled(text, st)));
                }
                if shown.is_empty() && !self.input.text.is_empty() {
                    lines.push(Line::from(Span::styled(
                        format!("  Enter uses \"{}\"", self.input.text.trim()),
                        style(theme, |t| t.overlay_muted),
                    )));
                }
                draw_lines(buf, mid, &lines, 0);
            }
            Phase::NeedPassphrase { server, error } => {
                let why = match server {
                    None => {
                        "TermOS keeps API keys in its secrets file, locked with your passphrase."
                            .into()
                    }
                    Some(s) => format!(
                        "What the MCP server {s} needs, your sign-in or its key, is in TermOS's secrets file, locked with your passphrase (not {s}'s)."
                    ),
                };
                let mut lines = wrap(
                    &format!("{why} Enter it to unlock the file until TermOS stops."),
                    mid.width,
                    fg(theme, |c| c.fg),
                    Span::raw(""),
                    "",
                );
                if let Some(e) = error {
                    lines.extend(wrap(
                        e,
                        mid.width,
                        fg(theme, |c| c.error),
                        Span::raw(""),
                        "",
                    ));
                }
                draw_lines(buf, mid, &lines, 0);
            }
            Phase::Failed(why) => {
                let mut lines = transcript(&view, theme, mid.width);
                lines.extend(wrap(
                    why,
                    mid.width,
                    fg(theme, |c| c.error),
                    Span::styled("! ".to_owned(), fg(theme, |c| c.error)),
                    "  ",
                ));
                draw_bottom(buf, mid, &lines, self.scroll);
            }
            Phase::Confirm(p) => {
                let panel_h = (mid.height * 3 / 5).max(6).min(mid.height);
                let top = TuiRect::new(mid.x, mid.y, mid.width, mid.height - panel_h);
                let lines = transcript(&view, theme, mid.width);
                draw_bottom(buf, top, &lines, 0);
                let panel = TuiRect::new(mid.x, mid.y + mid.height - panel_h, mid.width, panel_h);
                self.asked = (!self.covered).then(|| p.question.id());
                if self.asked != before {
                    self.calm = Calm::starts(Instant::now());
                    self.hasty = false;
                }
                render_confirm(buf, panel, p, theme, self.confirm_scroll, self.hasty);
            }
            Phase::Ready | Phase::Busy | Phase::Starting => {
                let lines = transcript(&view, theme, mid.width);
                let max = u16::try_from(lines.len())
                    .unwrap_or(u16::MAX)
                    .saturating_sub(mid.height);
                self.scroll = self.scroll.min(max);
                if lines.is_empty() && matches!(view.phase, Phase::Ready) {
                    let hello = format!(
                        "Ask the agent to do something in {}. Each tool call follows the {} profile; you approve what it asks for.",
                        view.workspace.display(),
                        view.profile
                    );
                    draw_lines(
                        buf,
                        mid,
                        &wrap(
                            &hello,
                            mid.width,
                            style(theme, |t| t.overlay_muted),
                            Span::raw(""),
                            "",
                        ),
                        0,
                    );
                } else {
                    draw_bottom(buf, mid, &lines, self.scroll);
                }
            }
        }
        self.page = mid.height;
    }
}

impl AgentWindow {
    fn render_saved(&mut self, area: TuiRect, buf: &mut Buffer, theme: &Theme) {
        let mut lines = vec![Line::from(Span::styled(
            "Resume a conversation (↑↓, Enter; Esc closes):".to_owned(),
            style(theme, |t| t.overlay_title),
        ))];
        if self.saved.is_empty() {
            lines.push(Line::from(Span::styled(
                "  no saved conversations".to_owned(),
                style(theme, |t| t.overlay_muted),
            )));
        }
        let start = self
            .sel
            .saturating_sub(usize::from(area.height.saturating_sub(3)));
        for (i, s) in self.saved.iter().enumerate().skip(start) {
            let when: String = s
                .updated
                .chars()
                .take(16)
                .collect::<String>()
                .replace('T', " ");
            let text = format!("  {when}  {}  · {} {}", s.title(), s.provider, s.model);
            let st = if i == self.sel {
                style(theme, |t| t.overlay_selected)
            } else {
                fg(theme, |c| c.fg)
            };
            lines.push(Line::from(Span::styled(text, st)));
        }
        draw_lines(buf, area, &lines, 0);
    }
}

/// Lines from the top of `area`, skipping `skip`.
fn draw_lines(buf: &mut Buffer, area: TuiRect, lines: &[Line<'static>], skip: usize) {
    for (y, l) in lines
        .iter()
        .skip(skip)
        .take(usize::from(area.height))
        .enumerate()
    {
        put_line(buf, area, y as u16, l);
    }
}

/// The last lines in `area`, `scroll` lines up from the end.
fn draw_bottom(buf: &mut Buffer, area: TuiRect, lines: &[Line<'static>], scroll: u16) {
    let h = usize::from(area.height);
    let end = lines.len().saturating_sub(usize::from(scroll));
    let start = end.saturating_sub(h);
    draw_lines(buf, area, &lines[start..end], 0);
}

/// The question whether the agent may have what the project has for agents. The
/// keys come before the explanation, which a small window cuts.
fn use_rules(what: &str, hasty: bool, width: u16, theme: &Theme) -> Vec<Line<'static>> {
    let para = |text: &str, st: TuiStyle| wrap(text, width, st, Span::raw(""), "");
    let bold = style(theme, |t| Style::new().fg(t.colors.fg).bold());
    let mut lines = para(&format!("This project has {what}. Use them?"), bold);
    let keys = if hasty {
        "This has just come up: read it, then press again"
    } else {
        "y use them · n work without them"
    };
    lines.extend(para(keys, style(theme, |t| t.overlay_key)));
    lines.push(Line::from(""));
    lines.extend(para(
        "They are text that somebody wrote for agents, and tell this one how to work here. What it \
         does is still asked about as before. TermOS keeps your answer for this project, also when \
         the text changes; `termos trust --forget` makes it ask again.",
        style(theme, |t| t.overlay_muted),
    ));
    lines
}

/// The question whether the agent may summarise its older turns, below the
/// conversation.
fn may_summarise(
    used: u64,
    window: u64,
    hasty: bool,
    width: u16,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let how = if used < window {
        "nearly as long as the model takes"
    } else {
        "longer than the model takes"
    };
    let what = format!(
        "This conversation is {how} ({} of {} tokens). Let the agent summarise its older turns? \
         Your messages stay word for word, and all of it stays readable here.",
        human(used),
        human(window)
    );
    let keys = if hasty {
        "This has just come up: read it, then press again"
    } else {
        "y summarise · n go on without · Esc cancels"
    };
    let para = |text: &str, st: TuiStyle| wrap(text, width, st, Span::raw(""), "");
    let bar = Span::styled("─".repeat(usize::from(width)), fg(theme, |c| c.warn));
    let mut lines = vec![Line::from(bar)];
    lines.extend(para(&what, fg(theme, |c| c.fg)));
    lines.extend(para(keys, style(theme, |t| t.overlay_key)));
    lines
}

fn render_confirm(
    buf: &mut Buffer,
    area: TuiRect,
    p: &agent::Pending,
    theme: &Theme,
    scroll: u16,
    hasty: bool,
) {
    let bar = Line::from(Span::styled(
        "─".repeat(usize::from(area.width)),
        fg(theme, |c| c.warn),
    ));
    put_line(buf, area, 0, &bar);
    let mut head = wrap(
        &p.summary,
        area.width,
        style(theme, |t| Style::new().fg(t.colors.fg).bold()),
        Span::styled(
            "Allow? ".to_owned(),
            style(theme, |t| Style::new().fg(t.colors.warn).bold()),
        ),
        "       ",
    );
    head.truncate(3);
    head.push(Line::from(Span::styled(
        format!("It asks because {}.", p.why),
        style(theme, |t| t.overlay_muted),
    )));
    let mut body: Vec<Line<'static>> = Vec::new();
    match &p.preview {
        Preview::Diff { diff, created, .. } => {
            if *created {
                body.push(Line::from(Span::styled(
                    "(a new file)".to_owned(),
                    style(theme, |t| t.overlay_muted),
                )));
            }
            for l in diff.lines() {
                let st = if l.starts_with("+++") || l.starts_with("---") {
                    style(theme, |t| t.overlay_muted)
                } else if l.starts_with('+') {
                    tui_style(Style::new().fg(termos_render::color::Color::rgb(0x57, 0xab, 0x5a)))
                } else if l.starts_with('-') {
                    fg(theme, |c| c.error)
                } else if l.starts_with("@@") {
                    fg(theme, |c| c.accent)
                } else {
                    fg(theme, |c| c.fg)
                };
                let text: String = l.chars().take(usize::from(area.width)).collect();
                body.push(Line::from(Span::styled(text, st)));
            }
        }
        Preview::Command { line, network } => {
            body.extend(wrap(
                line,
                area.width,
                fg(theme, |c| c.fg),
                Span::styled("$ ".to_owned(), fg(theme, |c| c.accent)),
                "  ",
            ));
            if *network {
                body.push(Line::from(Span::styled(
                    "with network access: what it reads, it can send away".to_owned(),
                    fg(theme, |c| c.warn),
                )));
            }
        }
        Preview::Fetch { url } => body.extend(wrap(
            url,
            area.width,
            fg(theme, |c| c.fg),
            Span::raw("GET "),
            "    ",
        )),
        Preview::Mcp { server, tool, args } => {
            body.push(Line::from(Span::styled(
                format!("MCP server {server}, tool {tool}"),
                fg(theme, |c| c.fg),
            )));
            body.extend(wrap(
                args,
                area.width,
                style(theme, |t| t.overlay_muted),
                Span::raw(""),
                "",
            ));
        }
        Preview::None => {}
    }
    let keys = if hasty {
        "This has just come up: read it, then press again"
    } else if p.remember {
        "y allow · a allow for this session · n refuse · Esc stop the turn · ↑↓ scroll"
    } else {
        "y allow · n refuse · Esc stop the turn · ↑↓ scroll (this always asks)"
    };
    let foot = Line::from(Span::styled(
        keys.to_owned(),
        style(theme, |t| t.overlay_key),
    ));
    let mut y = 1u16;
    for l in &head {
        put_line(buf, area, y, l);
        y += 1;
    }
    let body_h = area.height.saturating_sub(y + 1);
    let max_scroll = u16::try_from(body.len())
        .unwrap_or(u16::MAX)
        .saturating_sub(body_h);
    let skip = usize::from(scroll.min(max_scroll));
    for l in body.iter().skip(skip).take(usize::from(body_h)) {
        put_line(buf, area, y, l);
        y += 1;
    }
    put_line(buf, area, area.height - 1, &foot);
}

/// Above the agent's notes.
const SUMMARY: &str = "Summary by the agent. It reads this in place of its older turns; your messages \
     stay word for word. Say so if something is wrong.";

/// The conversation as lines for `width` columns.
fn transcript(view: &View, theme: &Theme, width: u16) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    for item in &view.items {
        match item {
            Item::User(t) => {
                out.push(Line::from(""));
                out.extend(wrap(
                    t,
                    width,
                    style(theme, |t| Style::new().fg(t.colors.fg).bold()),
                    Span::styled("› ".to_owned(), fg(theme, |c| c.accent)),
                    "  ",
                ));
            }
            Item::Assistant { text, .. } => {
                if !text.trim().is_empty() {
                    out.extend(wrap(
                        text.trim_matches('\n'),
                        width,
                        fg(theme, |c| c.fg),
                        Span::raw("  "),
                        "  ",
                    ));
                }
            }
            Item::Thinking { text, .. } => {
                if !text.trim().is_empty() {
                    let st = tui_style(Style::new().fg(theme.colors.muted).attrs(Attrs::ITALIC));
                    out.extend(wrap(
                        text.trim(),
                        width,
                        st,
                        Span::styled("  ∴ ".to_owned(), st),
                        "    ",
                    ));
                }
            }
            Item::Tool(t) => {
                let (mark, st) = match &t.state {
                    ToolState::Asking => ("?", fg(theme, |c| c.warn)),
                    ToolState::Running => ("…", fg(theme, |c| c.accent)),
                    ToolState::Done => ("✓", fg(theme, |c| c.muted)),
                    ToolState::Failed => ("✗", fg(theme, |c| c.error)),
                    ToolState::Denied(_) | ToolState::Cancelled => ("⊘", fg(theme, |c| c.error)),
                };
                let mut lines = wrap(
                    &t.summary,
                    width,
                    fg(theme, |c| c.fg),
                    Span::styled(format!("  {mark} "), st),
                    "    ",
                );
                match &t.state {
                    ToolState::Denied(why) => lines.push(Line::from(Span::styled(
                        format!("    not run: {why}"),
                        fg(theme, |c| c.error),
                    ))),
                    ToolState::Cancelled => lines.push(Line::from(Span::styled(
                        "    cancelled".to_owned(),
                        fg(theme, |c| c.error),
                    ))),
                    _ => {}
                }
                out.extend(lines);
                if let Some(term) = &t.term {
                    out.extend(term_lines(term, width, 4));
                }
                if let Some(r) = &t.result {
                    for l in r.lines().take(6) {
                        let l = l.replace('\t', "  ");
                        let text: String = l
                            .chars()
                            .take(usize::from(width.saturating_sub(4)))
                            .collect();
                        out.push(Line::from(Span::styled(
                            format!("    {text}"),
                            style(theme, |t| t.overlay_muted),
                        )));
                    }
                }
            }
            Item::Summary(t) => {
                let muted = style(theme, |t| t.overlay_muted);
                let title = Span::styled("  — ", muted);
                out.extend(wrap(SUMMARY, width, muted, title, "    "));
                out.extend(wrap(t, width, muted, Span::raw("    "), "    "));
            }
            Item::Notice(t) => {
                let muted = style(theme, |t| t.overlay_muted);
                out.extend(wrap(t, width, muted, Span::styled("  — ", muted), "    "));
            }
            Item::Error(t) => out.extend(wrap(
                t,
                width,
                fg(theme, |c| c.error),
                Span::styled("  ! ".to_owned(), fg(theme, |c| c.error)),
                "    ",
            )),
        }
    }
    out
}

// ---------------------------------------------------------------------
// The audit viewer

/// The agents' audit logs: a list of sessions, each checked, and the
/// entries of the one selected.
#[derive(Debug)]
pub struct AuditViewer {
    dir: PathBuf,
    logs: Vec<(PathBuf, String, bool)>,
    sel: usize,
    entries: Vec<audit::Entry>,
    scroll: u16,
    focus_entries: bool,
}

impl AuditViewer {
    pub fn open(dir: &Path, session: &str) -> Self {
        let mut v = Self {
            dir: dir.to_owned(),
            logs: Vec::new(),
            sel: 0,
            entries: Vec::new(),
            scroll: 0,
            focus_entries: false,
        };
        v.reload();
        if !session.is_empty()
            && let Some(i) = v
                .logs
                .iter()
                .position(|(p, _, _)| p.file_stem().is_some_and(|s| s == session))
        {
            v.sel = i;
            v.focus_entries = true;
        }
        v.load_entries();
        v
    }

    fn reload(&mut self) {
        let hist = history::dir(self.dir.parent().unwrap_or(&self.dir));
        self.logs = audit::list(&self.dir)
            .into_iter()
            .map(|p| {
                let id = p
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let head = Saved::load(&hist, &id).ok().and_then(|s| s.audit_head);
                let (status, ok) = match audit::verify_with_head(&p, head.as_deref()) {
                    Ok(v) => (format!("✓ {} entries", v.entries), true),
                    Err(e) => (format!("✗ {e}"), false),
                };
                (p, status, ok)
            })
            .collect();
    }

    fn load_entries(&mut self) {
        self.entries = self
            .logs
            .get(self.sel)
            .and_then(|(p, _, _)| audit::read(p).ok())
            .unwrap_or_default();
        self.scroll = 0;
    }
}

impl App for AuditViewer {
    fn icon(&self) -> termos_render::icons::Icon {
        termos_render::icons::Icon::Audit
    }

    fn title(&self) -> String {
        "Agent audit logs".into()
    }

    fn handle_key(&mut self, k: KeyEvent) -> AppEffect {
        match k.code {
            KeyCode::Esc | KeyCode::Char('q') => AppEffect::Close,
            KeyCode::Tab | KeyCode::Enter => {
                self.focus_entries = !self.focus_entries;
                AppEffect::Redraw
            }
            KeyCode::Char('r') => {
                self.reload();
                self.load_entries();
                AppEffect::Redraw
            }
            KeyCode::Up | KeyCode::Char('k') if self.focus_entries => {
                self.scroll = self.scroll.saturating_sub(1);
                AppEffect::Redraw
            }
            KeyCode::Down | KeyCode::Char('j') if self.focus_entries => {
                self.scroll = self.scroll.saturating_add(1);
                AppEffect::Redraw
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.sel = self.sel.saturating_sub(1);
                self.load_entries();
                AppEffect::Redraw
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.sel = (self.sel + 1).min(self.logs.len().saturating_sub(1));
                self.load_entries();
                AppEffect::Redraw
            }
            _ => AppEffect::None,
        }
    }

    fn render(&mut self, area: TuiRect, buf: &mut Buffer, theme: &Theme) {
        if area.width < 10 || area.height < 4 {
            return;
        }
        let inner = TuiRect::new(area.x + 1, area.y, area.width - 2, area.height);
        let list_h = (inner.height / 3)
            .max(3)
            .min(inner.height.saturating_sub(2));
        let mut lines = vec![Line::from(Span::styled(
            format!(
                "{} logs in {} (r re-checks · Tab entries · q closes)",
                self.logs.len(),
                self.dir.display()
            ),
            style(theme, |t| t.overlay_title),
        ))];
        if self.logs.is_empty() {
            lines.push(Line::from(Span::styled(
                "  no agent sessions yet".to_owned(),
                style(theme, |t| t.overlay_muted),
            )));
        }
        let start = self
            .sel
            .saturating_sub(usize::from(list_h.saturating_sub(2)));
        for (i, (p, status, ok)) in self.logs.iter().enumerate().skip(start) {
            let id = p
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            let st = if i == self.sel && !self.focus_entries {
                style(theme, |t| t.overlay_selected)
            } else if *ok {
                fg(theme, |c| c.fg)
            } else {
                fg(theme, |c| c.error)
            };
            lines.push(Line::from(Span::styled(format!("  {id}  {status}"), st)));
        }
        draw_lines(
            buf,
            TuiRect::new(inner.x, inner.y, inner.width, list_h),
            &lines,
            0,
        );
        let rest = TuiRect::new(
            inner.x,
            inner.y + list_h,
            inner.width,
            inner.height - list_h,
        );
        put_line(
            buf,
            rest,
            0,
            &Line::from(Span::styled(
                "─".repeat(usize::from(rest.width)),
                style(theme, |t| t.border),
            )),
        );
        let mut lines: Vec<Line<'static>> = Vec::new();
        for e in &self.entries {
            let time: String = e.time.chars().skip(11).take(8).collect();
            let (text, st) = match &e.event {
                audit::Event::Session {
                    profile,
                    provider,
                    model,
                    workspace,
                    sandbox,
                } => (
                    format!("session  {profile} · {provider} {model} · {workspace} · {sandbox}"),
                    fg(theme, |c| c.accent),
                ),
                audit::Event::Tool {
                    tool,
                    args,
                    decision,
                    reason,
                    result,
                    ok,
                    ..
                } => {
                    let args = args.to_string();
                    let args: String = args.chars().take(120).collect();
                    let mut t = format!("{decision:<9} {tool} {args}  ({reason})");
                    if let Some(r) = result {
                        t.push_str(&format!(" → {}", r.replace('\t', " ")));
                    }
                    let st = match (decision.as_str(), ok) {
                        ("denied" | "refused" | "invalid" | "cancelled", _) | (_, Some(false)) => {
                            fg(theme, |c| c.warn)
                        }
                        _ => fg(theme, |c| c.fg),
                    };
                    (t, st)
                }
                audit::Event::Note { text } => (
                    format!("note     {text}"),
                    style(theme, |t| t.overlay_muted),
                ),
                audit::Event::Handoff {
                    task,
                    task_kind,
                    backend,
                    model,
                    account,
                    outcome,
                    detail,
                } => {
                    let to = [backend.as_str(), account.as_str(), model.as_str()]
                        .iter()
                        .filter(|s| !s.is_empty())
                        .copied()
                        .collect::<Vec<_>>()
                        .join(" · ");
                    let st = match outcome.as_str() {
                        "failed" | "stopped" | "skipped" | "fell-back" => fg(theme, |c| c.warn),
                        _ => fg(theme, |c| c.fg),
                    };
                    (
                        format!("{outcome:<9} {task} {task_kind} → {to}  {detail}"),
                        st,
                    )
                }
            };
            lines.extend(wrap(
                &text,
                rest.width,
                st,
                Span::styled(format!("{time} "), style(theme, |t| t.overlay_muted)),
                "         ",
            ));
        }
        let body = TuiRect::new(
            rest.x,
            rest.y + 1,
            rest.width,
            rest.height.saturating_sub(1),
        );
        let max = u16::try_from(lines.len())
            .unwrap_or(u16::MAX)
            .saturating_sub(body.height);
        self.scroll = self.scroll.min(max);
        draw_lines(buf, body, &lines, usize::from(self.scroll));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use termos_core::app::render_app;
    use termos_core::config::Config;
    use termos_core::paths::Paths;

    /// A window for `config`, once `ready` holds of what it shows.
    fn window(config: &str, kind: LaunchKind, arg: &str, ready: &str) -> Box<dyn App> {
        let dir = tempfile::tempdir().expect("tempdir").keep();
        let config = Config::parse(config, Path::new("config.toml")).expect("a config");
        let paths = Paths {
            config_dir: dir.join("config"),
            state_dir: dir.join("state"),
            runtime_dir: dir.join("run"),
            data_dir: dir.join("data"),
        };
        let ctx = LaunchContext {
            config: &config,
            paths: &paths,
            cwd: Some(Path::new("/work")),
            socket: None,
            session: "main",
        };
        let launcher = AgentLauncher::new(None, None, None);
        let mut w = launcher.open(kind, arg, &ctx).expect("a window");
        let until = Instant::now() + std::time::Duration::from_secs(20);
        while !shown(w.as_mut()).contains(ready) {
            let shown = shown(w.as_mut());
            assert!(Instant::now() < until, "no {ready:?} on\n{shown}");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let _ = std::fs::remove_dir_all(dir);
        w
    }

    fn shown(w: &mut dyn App) -> String {
        let mut grid = Grid::new(70, 12);
        render_app(w, &Theme::default(), &mut grid, Rect::new(0, 0, 70, 12));
        grid.to_text()
    }

    #[test]
    fn a_sandbox_that_does_not_hold_is_a_warning() {
        let theme = Theme::default();
        let (quiet, warn) = (fg(&theme, |c| c.muted), fg(&theme, |c| c.warn));
        assert_ne!(quiet, warn);
        for name in ["sandbox: bubblewrap + Landlock", "sandbox: AppContainer"] {
            for (held, style) in [
                (Confinement::Full, quiet),
                (Confinement::Partial, warn),
                (Confinement::None, warn),
            ] {
                assert_eq!(sandbox_span(name, held, &theme).style, style, "{name}");
            }
        }
    }

    /// Nothing to talk to: a key and a click lead to the start page, with
    /// what was typed for the agent.
    #[test]
    fn a_window_that_cannot_start_leads_to_the_start_page() {
        let there = |first: Option<&str>| AppEffect::Instead {
            command: "start.open".into(),
            dir: Some("/work".into()),
            first: first.map(str::to_owned),
        };
        let mut w = window("", LaunchKind::Agent, "", "other ways to an AI agent");
        w.first_message("why?");
        assert_eq!(w.unsent().as_deref(), Some("why?"));
        let enter = KeyEvent::plain(KeyCode::Enter);
        assert_eq!(w.handle_key(enter), there(Some("why?")));
        let screen = shown(w.as_mut());
        let y = screen.lines().position(|l| l.contains("other ways"));
        let click = MouseEvent {
            kind: MouseKind::Down(MouseButton::Left),
            x: 5,
            y: u16::try_from(y.expect("there")).expect("short"),
            mods: Mods::empty(),
        };
        assert_eq!(w.handle_mouse(click), there(None));
        assert_eq!(
            w.handle_mouse(MouseEvent { y: 0, ..click }),
            AppEffect::None
        );
        assert_eq!(
            w.handle_key(KeyEvent::plain(KeyCode::Esc)),
            AppEffect::Close
        );
    }

    /// The provider that was chosen, and not the model of the profile's own.
    #[test]
    fn a_chosen_provider_is_taken_without_the_profiles_model() {
        let config = "[agents.providers.cloud]\nkind = \"openai-compatible\"\nbase-url = \"http://127.0.0.1:9/v1\"\n\
                      [agents.providers.\"my box\"]\nkind = \"openai-compatible\"\nbase-url = \"http://127.0.0.1:9/v1\"\n\
                      [agents.profiles.default]\nprovider = \"cloud\"\nmodel = \"cloud-model\"\n";
        let mut w = window(
            config,
            LaunchKind::AgentWith,
            "my box",
            "Pick a model from my box",
        );
        // Nobody answers there: this window has a way out too. What was typed
        // was for the model's name.
        assert!(shown(w.as_mut()).contains("other ways"));
        w.first_message("why?");
        w.handle_key(KeyEvent::ch('x'));
        assert_eq!(
            w.handle_key(KeyEvent::ctrl('o')),
            AppEffect::Instead {
                command: "start.open".into(),
                dir: Some("/work".into()),
                first: Some("why?".into()),
            }
        );
        window(config, LaunchKind::AgentWith, "cloud", "cloud-model");
        window(
            config,
            LaunchKind::AgentWith,
            "my box org/m 1",
            "my box org/m 1",
        );
    }

    #[test]
    fn numbers_stay_short() {
        for (n, shown) in [
            (999, "999"),
            (8192, "8.2k"),
            (99_949, "99.9k"),
            (99_960, "100k"),
            (131_072, "131k"),
            (999_499, "999k"),
            (999_600, "1.0M"),
            (1_048_576, "1.0M"),
        ] {
            assert_eq!(human(n), shown);
        }
    }

    /// Terminals send the end of a line as `\r`, and code has tabs: a paste is
    /// on the line as it was, and can be seen there.
    #[test]
    fn a_paste_of_lines_is_seen() {
        let mut e = LineEdit::default();
        e.insert("if a\r\n\tb\rc\n");
        assert_eq!(e.text, "if a\n\tb\nc\n");
        e.insert("d");
        assert_eq!(e.view(40, false), ("if a⏎ b⏎c⏎d".into(), 11));
        assert_eq!(e.view(4, false), ("c⏎d".into(), 3));
    }

    #[test]
    fn wrapping_and_the_input_line() {
        let st = TuiStyle::default();
        let lines = wrap("one two three four", 12, st, Span::raw("› "), "  ");
        let text: Vec<String> = lines.iter().map(ToString::to_string).collect();
        assert_eq!(text, ["› one two", "  three four"]);
        let mut e = LineEdit::default();
        for c in "héllo".chars() {
            e.key(KeyEvent::plain(KeyCode::Char(c)));
        }
        e.key(KeyEvent::plain(KeyCode::Left));
        e.key(KeyEvent::plain(KeyCode::Backspace));
        assert_eq!(e.text, "hélo");
        assert_eq!(e.view(20, true).0, "••••");
        e.key(KeyEvent::ctrl('u'));
        assert!(e.text.is_empty());
    }
}
