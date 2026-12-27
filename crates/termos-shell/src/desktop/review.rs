// SPDX-License-Identifier: GPL-3.0-or-later
//! Review windows and the agents whose work they show (D-114, D-139).
//!
//! A review's comments go to the agent that works in the same checkout,
//! wherever it runs: a window of its own, typed into a shell, or TermOS's
//! own agent. The other way round, a review learns what that agent said
//! last. The window stays open, with its comments, until they are on their
//! way.

use std::path::{Path, PathBuf};

use termos_core::app::{AgentSaid, App, LaunchKind};
use termos_core::clipboard::ClipSource;
use termos_core::ids::PaneId;
use termos_core::input::{KeyCode, KeyEvent};
use termos_wm::workspace::SplitHow;

use super::ask::same_project;
use super::listing::Turn;
use super::{Desktop, FirstMessage, PaneKind, by_hand, encode_paste, first_prompt_args};
use crate::attention::short;
use crate::commands::Command;
use crate::menu::Entry;
use crate::notify::Level;

/// A review's comments on their way to an agent.
#[derive(Debug, Clone)]
pub(super) struct Comments {
    /// The worktree TermOS made there, by its name.
    pub(super) worktree: Option<String>,
    /// The checkout they are about.
    pub(super) dir: PathBuf,
    pub(super) text: String,
    /// Only into its prompt: others wrote a part of it.
    pub(super) paste: bool,
}

/// `review.send`'s choice to put them on the clipboard.
const COPY: &str = "copy";

impl Desktop {
    /// The folder a command named, else the one of what has the focus: a
    /// shell's, or the one an app window is about. Not the one TermOS was
    /// started in: that would be another project, without a word.
    pub(super) fn folder_named(&mut self, dir: &str, command: &str) -> Option<PathBuf> {
        if !dir.is_empty() {
            return Some(self.resolve_path(dir));
        }
        if self
            .focused()
            .is_some_and(|id| self.remote_of(id).is_some())
        {
            self.notify(
                Level::Info,
                format!("this pane is on another machine; `{command} FOLDER` is for one here"),
            );
            return None;
        }
        let here = self.focused_cwd();
        if here.is_none() {
            self.notify(
                Level::Info,
                format!(
                    "this window has no folder: go to a pane in the project, or `{command} FOLDER`"
                ),
            );
        }
        here
    }

    /// Opens a review window, or shows the one already open for the same
    /// checkout.
    pub(super) fn open_review(&mut self, kind: LaunchKind, arg: &str) {
        let named = |d: PathBuf| d.display().to_string();
        let arg = match kind {
            LaunchKind::ReviewSince => {
                let (base, dir) = arg.split_once(char::is_whitespace).unwrap_or((arg, ""));
                let Some(dir) = self.folder_named(dir.trim(), "review.since BRANCH") else {
                    return;
                };
                format!("{base} {}", named(dir))
            }
            // By its name: from the repository of the pane in front.
            LaunchKind::WorktreeReview if !arg.is_empty() => arg.to_owned(),
            _ => match self.folder_named(
                arg,
                match kind {
                    LaunchKind::ReviewTurn => "review.turn",
                    LaunchKind::Undo => "undo.open",
                    _ => "review.open",
                },
            ) {
                Some(dir) => named(dir),
                None => return,
            },
        };
        let app = match self.launcher_app(kind, &arg) {
            Ok(app) => app,
            Err(e) => {
                self.notify(Level::Error, e);
                return;
            }
        };
        let same = |open: &dyn App| match kind {
            // With this very branch, or this very window.
            LaunchKind::ReviewSince | LaunchKind::ReviewTurn | LaunchKind::Undo => {
                open.reopen() == app.reopen()
            }
            _ => open.reviews().is_some() && open.reviews() == app.reviews(),
        };
        // The one with comments, else one that was put aside.
        let aside: Vec<PaneId> = self
            .session
            .workspaces
            .iter()
            .flat_map(|w| w.minimized())
            .collect();
        let open = self
            .panes
            .iter()
            .filter_map(|(id, p)| match &p.kind {
                PaneKind::App(a) if same(a.as_ref()) => {
                    Some((a.unsent().is_some(), aside.contains(id), *id))
                }
                _ => None,
            })
            .max()
            .map(|(.., id)| id);
        match open {
            Some(id) => self.show_pane(id),
            None => {
                self.open_launched(app);
                self.tell_reviews();
            }
        }
    }

    /// `termos check` for the checkout of `dir`, in a window. While it runs
    /// there, that one is shown. When somebody else has them run, a window
    /// would only say so.
    pub(super) fn open_check(&mut self, dir: &str, area: termos_render::grid::Rect) {
        let Some(dir) = self.folder_named(dir, "review.check") else {
            return;
        };
        if let Some(old) = self.check_panes.remove(&dir)
            && let Some(p) = self.panes.get(&old)
        {
            let runs =
                matches!(&p.kind, PaneKind::Term { vt, .. } if vt.command_running() != Some(false));
            if runs {
                self.check_panes.insert(dir, old);
                self.show_pane(old);
                return;
            }
            self.close_pane(old);
        }
        let running = self.launch_context().and_then(|(launcher, cwd)| {
            let ctx = termos_core::app::LaunchContext {
                config: &self.config,
                paths: &self.opts.paths,
                cwd: cwd.as_deref(),
                socket: self.opts.server_socket.as_deref(),
                session: &self.session.name,
            };
            launcher.checks_running(&dir, &ctx)
        });
        if let Some(says) = running {
            self.notify(Level::Info, says);
            return;
        }
        let named = dir.display().to_string();
        if let Some(id) = self.open_termos_window(&["check", "--wait", &named], "check", area) {
            self.check_panes.insert(dir, id);
        }
    }

    /// `termos pr follow` for the checkout of `dir`, in a window that is put
    /// aside at once: it has something to say only now and then, and says it
    /// by itself. While it runs there, that one is shown.
    pub(super) fn open_follow(&mut self, dir: &str, area: termos_render::grid::Rect) {
        let Some(dir) = self.folder_named(dir, "review.follow") else {
            return;
        };
        self.follow_panes
            .retain(|_, id| self.panes.contains_key(id));
        let mut open = self.follow_panes.iter();
        let open = open.find(|(d, _)| same_project(Some(d), Some(&dir)));
        if let Some(id) = open.map(|(_, id)| *id) {
            self.show_pane(id);
            return;
        }
        let Some(exe) = self.termos_exe() else {
            self.notify(Level::Error, "cannot find the termos program");
            return;
        };
        let named = dir.display().to_string();
        let args = ["pr", "follow", "--window", &named].map(str::to_owned);
        // Not in the checkout: on Windows a folder in which a program runs
        // cannot be put away.
        let there = self.opts.paths.state_dir.clone();
        let there = std::fs::create_dir_all(&there).is_ok().then_some(there);
        let size = (area.w * 7 / 10, area.h / 2);
        let program = (exe.display().to_string(), args.to_vec());
        let id = match self.spawn_pane(there, size, Some(program)) {
            Ok(id) => id,
            Err(e) => {
                self.notify(Level::Error, format!("cannot follow it: {e}"));
                return;
            }
        };
        let name = dir.file_name().map(|n| n.to_string_lossy().into_owned());
        if let Some(p) = self.panes.get_mut(&id) {
            p.title = format!("PR {}", name.unwrap_or_default());
        }
        let ws = self.session.active_mut();
        ws.add_float_behind(id, area);
        if !ws.minimized().contains(&id) {
            ws.toggle_minimize(id);
        }
        self.follow_panes.insert(dir, id);
        self.layout_changed = true;
        self.dirty = true;
    }

    /// The agents that work in the checkout `dir`, the one that finished
    /// last first: it did the work.
    fn agents_at(&self, worktree: Option<&str>, dir: &Path) -> Vec<PaneId> {
        let its_own = |id: PaneId| {
            self.cwd_of(id).is_none()
                && worktree.is_some_and(|w| {
                    self.session
                        .find(id)
                        .and_then(|i| self.session.workspaces.get(i))
                        .is_some_and(|ws| ws.name == w)
                })
        };
        let mut found: Vec<PaneId> = self
            .panes
            .iter()
            .filter(|(id, p)| {
                // The folder of some programs is not known on macOS and
                // Windows: an agent's window in the worktree's workspace.
                (p.agent.is_some() && its_own(**id))
                    || same_project(self.cwd_of(**id).as_deref(), Some(dir))
            })
            .map(|(id, _)| *id)
            .filter(|id| self.agent_in(*id).is_some())
            .collect();
        found.sort_by_key(|id| {
            let told = self.panes.get(id).and_then(|p| p.told);
            (std::cmp::Reverse(told.map(|(t, _)| t)), *id)
        });
        found
    }

    /// The workspace of the worktree `name` in the folder `path`. Another
    /// repository's worktree can have the same name.
    pub(super) fn worktree_workspace(&self, name: &str, path: &Path) -> Option<usize> {
        let folders = |i: usize| -> Vec<PathBuf> {
            let panes = self.session.workspaces[i].panes();
            panes.into_iter().filter_map(|p| self.cwd_of(p)).collect()
        };
        let named = || {
            let all = self.session.workspaces.iter().enumerate();
            all.filter(|(_, w)| w.name == name).map(|(i, _)| i)
        };
        named()
            .find(|i| {
                let here = folders(*i);
                here.iter().any(|d| same_project(Some(d), Some(path)))
            })
            // The system does not say where any of its programs is.
            .or_else(|| named().find(|i| folders(*i).is_empty()))
    }

    /// `worktree.at VERB FOLDER`.
    pub(super) fn worktree_at(&mut self, arg: &str, area: termos_render::grid::Rect) {
        let Some((verb, dir)) = arg.split_once(' ') else {
            return;
        };
        if verb == "open" {
            self.open_worktree(dir, area);
        } else {
            self.open_termos_window(
                &["worktree", "--wait", verb, dir],
                &format!("worktree {verb}"),
                area,
            );
        }
    }

    /// Tells every review window what the agents in its checkout said last.
    pub(super) fn tell_reviews(&mut self) {
        let windows: Vec<(PaneId, PathBuf)> = self
            .panes
            .iter()
            .filter_map(|(id, p)| match &p.kind {
                PaneKind::App(app) => Some((*id, app.reviews()?)),
                PaneKind::Term { .. } => None,
            })
            .collect();
        for (window, dir) in windows {
            let agents = self.agents_at(None, &dir);
            // One that works has changes nobody has spoken of yet.
            let said: Vec<AgentSaid> = if agents.iter().any(|id| self.works(*id)) {
                Vec::new()
            } else {
                agents.iter().filter_map(|id| self.said_in(*id)).collect()
            };
            if let Some(PaneKind::App(app)) = self.panes.get_mut(&window).map(|p| &mut p.kind) {
                app.agents_said(said);
                self.dirty = true;
            }
        }
    }

    /// Whether the agent in `id` is in the middle of a turn.
    fn works(&self, id: PaneId) -> bool {
        self.panes.get(&id).is_some_and(|p| match &p.kind {
            PaneKind::Term { .. } => p.heard.turn == Turn::Working,
            PaneKind::App(app) => app.busy(),
        })
    }

    /// What the agent in `id` said when its last turn ended.
    fn said_in(&self, id: PaneId) -> Option<AgentSaid> {
        let p = self.panes.get(&id)?;
        let text = match &p.kind {
            PaneKind::Term { .. } => p.said.clone(),
            PaneKind::App(app) => app.said(),
        }?;
        Some(AgentSaid {
            who: self.agent_in(id)?,
            text,
        })
    }

    /// A review's comments, sent from its window: to the agent there; the
    /// user picks when there are several, or none in their own checkout. A
    /// worktree without one gets its agent.
    pub(super) fn send_review(&mut self, window: PaneId, c: Comments) {
        let agents = self.agents_at(c.worktree.as_deref(), &c.dir);
        match (agents.as_slice(), &c.worktree) {
            ([one], _) => self.deliver(window, *one, &c),
            ([], _) if c.paste => self.put_on_clipboard(window, c.text, "no agent works here"),
            ([], Some(_)) => self.start_worktree_agent(window, &c),
            _ => self.offer_review(window, &agents, c),
        }
    }

    /// Which agent, or which to start.
    fn offer_review(&mut self, window: PaneId, agents: &[PaneId], c: Comments) {
        let send = |to: String| Command::ReviewSend(window, to);
        let names: Vec<String> = agents.iter().map(|id| self.agent_label(*id)).collect();
        let mut entries: Vec<Entry> = agents
            .iter()
            .enumerate()
            .map(|(i, id)| {
                let mut label = names[i].clone();
                if names.iter().filter(|n| **n == label).count() > 1 {
                    label.push_str(&format!(" ({id})"));
                }
                if i == 0 && self.panes.get(id).is_some_and(|p| p.told.is_some()) {
                    label.push_str(" (finished last)");
                }
                Entry::item(label, send(id.0.to_string()))
            })
            .collect();
        let title = if agents.is_empty() {
            entries = self.new_agent_entries("Start", &send);
            "No agent works here"
        } else {
            "Which agent gets the comments?"
        };
        entries.push(Entry::item("Copy the comments", send(COPY.into())));
        self.comments.insert(window, c);
        let area = self.layout_area();
        self.open_menu(title, entries, area.x + area.w / 3, area.y + area.h / 3);
        if let Some(menu) = self.ui.menu.as_mut() {
            menu.select_first();
        }
    }

    /// "claude in 1:api: Fix the login", as the agent's program calls its
    /// window; "claude here" in this workspace, which is named after the
    /// review now.
    fn agent_label(&self, id: PaneId) -> String {
        let who = self.agent_in(id).unwrap_or_default();
        let place = if self.session.find(id) == Some(self.session.active_index()) {
            "here".to_owned()
        } else {
            format!("in {}", self.place_of(id))
        };
        let title = self.panes.get(&id).map(|p| match &p.name {
            Some(n) => n.clone(),
            None => p.title.clone(),
        });
        match title.map(|t| short(&t, 30)).filter(|t| !t.is_empty()) {
            Some(t) => format!("{who} {place}: {t}"),
            None => format!("{who} {place}"),
        }
    }

    /// `review.send WINDOW TO`: the menu's choice for the comments of that
    /// review: an agent's pane, a CLI to start, or the clipboard.
    pub(super) fn review_send(&mut self, window: PaneId, to: &str) {
        let Some(c) = self.comments.remove(&window) else {
            self.notify(Level::Info, "that review is closed");
            return;
        };
        if to == COPY {
            self.copy_text(c.text, ClipSource::App("review".into()));
            self.handed_over(window);
            return;
        }
        if let Ok(id) = to.parse::<u64>().map(PaneId) {
            if self.agents_at(c.worktree.as_deref(), &c.dir).contains(&id) {
                self.deliver(window, id, &c);
            } else {
                self.notify(Level::Warn, "that agent is gone: send them again");
            }
            return;
        }
        if c.paste {
            self.put_on_clipboard(window, c.text, "a new agent would send it at once");
            return;
        }
        // In the place of the review, which closes: not a window over it.
        if self.start_agent_with(to, Some(c.dir), &c.text, true) {
            self.started_with(window, to, c.text);
        }
    }

    /// An agent starts with the comments. It may stop at a question of its
    /// own first (a sign-in, an update), so they are kept.
    fn started_with(&mut self, window: PaneId, preset: &str, text: String) {
        self.remove_pane(window);
        if by_hand::is_by_hand(preset) {
            // Said already, and that they are for the user to paste.
            return;
        }
        self.copy_quietly(text, ClipSource::App("review".into()));
        self.notify(
            Level::Info,
            "the agent starts with the comments; they are on the clipboard too",
        );
    }

    /// Whether the agent in `id` can take a message now, as its hooks or its
    /// window say. Without a word from them it may be asking something, and
    /// an Enter would say yes. So it may in the middle of a turn, where the
    /// hooks do not tell of every question, or not at once; and when the
    /// user has begun to answer. Codex asks "Implement this plan?" after the
    /// turn, and its hooks do not say so. What the user has begun to type
    /// there is theirs to finish.
    fn takes_messages(&self, id: PaneId) -> bool {
        if self.driven_by_hand(id) {
            return false;
        }
        self.panes.get(&id).is_some_and(|p| match &p.kind {
            PaneKind::App(app) => !app.busy() && !app.drafting(),
            PaneKind::Term { pty, .. } => {
                !(p.answering || p.draft || p.noticed || p.heard.turn == Turn::Working)
                    && p.hooked.as_ref().is_some_and(|h| {
                        h.running
                            && h.cli != "codex"
                            && (h.group.is_none() || h.group == pty.foreground_group())
                    })
            }
        })
    }

    fn handed_over(&mut self, window: PaneId) {
        if let Some(PaneKind::App(app)) = self.panes.get_mut(&window).map(|p| &mut p.kind) {
            app.handed_over();
        }
    }

    /// What was chosen in a review goes to the clipboard, because `why`. The
    /// window stays.
    fn put_on_clipboard(&mut self, window: PaneId, text: String, why: &str) {
        self.copy_quietly(text, ClipSource::App("review".into()));
        self.handed_over(window);
        self.notify(Level::Info, format!("on the clipboard: {why}"));
    }

    /// The comments as the next message of the agent in `to`. The review
    /// closes: that agent's pane is what to watch now.
    fn deliver(&mut self, window: PaneId, to: PaneId, c: &Comments) {
        if self.driven_by_hand(to) && self.is_refused(to) {
            // The review keeps them.
            return;
        }
        let text = c.text.as_str();
        let who = self.agent_in(to).unwrap_or_default();
        if self.asks(to) {
            // The window would hide the question, and the keys go there.
            if let Some(w) = self.session.find(window) {
                let ws = &mut self.session.workspaces[w];
                if ws.is_floating(window) && !ws.minimized().contains(&window) {
                    ws.toggle_minimize(window);
                }
            }
            self.show_pane(to);
            let back = Command::ReviewOpen(String::new());
            let key = self.keys.key_for(&back).unwrap_or_else(|| back.to_string());
            self.notify(
                Level::Warn,
                format!("answer {who} first; {key} brings the review back, with its comments"),
            );
            return;
        }
        // What others wrote is sent by the user's own Enter.
        let sure = !c.paste && self.takes_messages(to);
        let pasted = format!(
            "press Enter in {who}'s prompt to send it: read it first (it is on the clipboard too)"
        );
        let mut says = format!("sent the review to {who}");
        match self.panes.get_mut(&to).map(|p| &mut p.kind) {
            Some(PaneKind::App(app)) => {
                // While it works its prompt takes text, but does not send.
                let taken = app.handle_paste(text);
                let entered = if sure {
                    app.handle_key(KeyEvent::plain(KeyCode::Enter))
                } else {
                    says = if c.paste {
                        pasted.clone()
                    } else if app.busy() {
                        format!("the review is in {who}'s prompt: Enter sends it when it is done")
                    } else {
                        format!(
                            "the review is in {who}'s prompt, after what you typed: Enter sends both"
                        )
                    };
                    termos_core::app::AppEffect::None
                };
                if !sure {
                    self.copy_quietly(text.to_owned(), ClipSource::App("review".into()));
                }
                self.app_effect(to, taken);
                self.app_effect(to, entered);
            }
            Some(PaneKind::Term { vt, .. }) => {
                let modes = vt.modes();
                if !modes.bracketed_paste && c.paste {
                    let why = format!("{who} does not take pasted text now");
                    self.put_on_clipboard(window, text.to_owned(), &why);
                    return;
                }
                if !modes.bracketed_paste {
                    // Every line would be a message of its own.
                    self.copy_quietly(text.to_owned(), ClipSource::App("review".into()));
                    self.notify(
                        Level::Info,
                        format!(
                            "{who} does not take pasted text now: the comments are on the clipboard, and still in the review"
                        ),
                    );
                    return;
                }
                let bytes = encode_paste(text, &modes);
                self.write_to_pane(to, bytes);
                if sure {
                    self.write_to_pane(to, b"\r".to_vec());
                } else {
                    // An Enter could say yes to something.
                    self.copy_quietly(text.to_owned(), ClipSource::App("review".into()));
                    says = if c.paste {
                        pasted
                    } else {
                        format!(
                            "look at {who}, then press Enter: the review is in its prompt (and on the clipboard)"
                        )
                    };
                }
            }
            None => return,
        }
        self.handed_over(window);
        self.remove_pane(window);
        self.show_pane(to);
        self.notify(Level::Info, says);
    }

    /// No agent runs in the worktree: one there with the comments as its
    /// first message, in the worktree's workspace (opened if need be). The
    /// worktree is the one in the review's folder, whatever others are
    /// called.
    fn start_worktree_agent(&mut self, window: PaneId, c: &Comments) {
        let area = self.layout_area();
        let dir = c.dir.display().to_string();
        let layout = self.launch_context().and_then(|(launcher, cwd)| {
            let ctx = termos_core::app::LaunchContext {
                config: &self.config,
                paths: &self.opts.paths,
                cwd: cwd.as_deref(),
                socket: self.opts.server_socket.as_deref(),
                session: &self.session.name,
            };
            launcher.worktree(&dir, &ctx).ok()
        });
        let agent = layout.as_ref().and_then(|l| l.agent.clone());
        let (Some(layout), Some(preset)) = (
            layout,
            agent.filter(|a| !first_prompt_args(a, "").is_empty() || by_hand::is_by_hand(a)),
        ) else {
            self.offer_review(window, &[], c.clone());
            return;
        };
        let Some(w) = self.worktree_workspace(&layout.name, &layout.path) else {
            self.open_worktree_with(&dir, area, FirstMessage::Text(&c.text));
            // It says so itself when it could not.
            if self
                .worktree_workspace(&layout.name, &layout.path)
                .is_some()
            {
                self.started_with(window, &preset, c.text.clone());
            }
            return;
        };
        let size = (area.w / 2, area.h);
        match self.spawn_agent_pane(&preset, Some(c.dir.clone()), size, Some(&c.text)) {
            Ok(id) => {
                self.session.select(w);
                let ws = self.session.active_mut();
                if !ws.add_split(id, SplitHow::Auto, area) {
                    ws.add_float(id, area);
                }
                self.started_with(window, &preset, c.text.clone());
                self.dirty = true;
                self.layout_changed = true;
            }
            Err(e) => self.notify(Level::Error, format!("cannot start {preset}: {e}")),
        }
    }
}
