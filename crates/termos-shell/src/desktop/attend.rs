// SPDX-License-Identifier: GPL-3.0-or-later
//! Agents that wait for the user (D-115, D-116): what their hooks and
//! programs' notifications do to the desktop, and the key that goes to
//! the one waiting longest. Also commands that finish where no one is
//! looking, and `pane.notify-when-done` (D-118).

use std::time::{Duration, Instant};

use termos_core::agents::{Asks, Question};
use termos_core::app::AppAttention;
use termos_core::ids::PaneId;
use termos_core::proto::ServerMsg;

use super::ask;
use super::listing::{Heard, Turn};
use super::{Desktop, PaneKind};
use crate::attention::{self, AgentEvent, Attention, EventKind, Hooked, Need};
use crate::notify::Level;
use crate::permission::Hold;

/// The longest message shown.
const MESSAGE_CHARS: usize = 120;

/// A pane armed with `pane.notify-when-done` and no shell integration is
/// done once it has been quiet this long after output (D-118).
pub(super) const QUIET: Duration = Duration::from_secs(5);

/// The longest command line quoted.
const COMMAND_CHARS: usize = 60;

/// How long after an agent said how its turn ended the command it was run as
/// is taken to have ended for that (`claude -p`).
pub(super) const JUST_NOW: Duration = Duration::from_secs(3);

/// What an agent or a program says, on one line. It can quote a command, and
/// goes to the terminal's own notifications too: masked, before it is cut.
fn said(message: &str) -> String {
    let mask = termos_core::redact::Redactor::new();
    attention::short(&mask.notice(message), MESSAGE_CHARS)
}

fn unix_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or_default()
}

/// Whether a command line is `tos notify --when-done` alone.
fn is_arming(command: &str) -> bool {
    let words: Vec<&str> = command.split_whitespace().collect();
    words == ["tos", "notify", "--when-done"]
}

/// `3m12s`, `45s`, `1h02m`.
pub(crate) fn took(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m{:02}s", s / 60, s % 60),
        _ => format!("{}h{:02}m", s / 3600, (s % 3600) / 60),
    }
}

impl Desktop {
    /// Where `id` is, for messages: `1:api`.
    /// Where a pane is, for the user, and the folder it works in.
    pub(crate) fn where_is(&self, id: PaneId) -> (String, Option<std::path::PathBuf>) {
        (self.place_of(id), self.cwd_of(id))
    }

    pub(super) fn place_of(&self, id: PaneId) -> String {
        self.session
            .workspaces
            .iter()
            .enumerate()
            .find(|(_, w)| w.panes().contains(&id))
            .map(|(i, w)| format!("{i}:{}", w.name))
            .unwrap_or_else(|| format!("pane {id}"))
    }

    /// A program in `id` sent a notification (OSC 9, 99, 777).
    pub(super) fn program_notice(&mut self, id: PaneId, title: &str, body: &str) {
        let Some(pane) = self.panes.get(&id) else {
            return;
        };
        let who = match &pane.kind {
            PaneKind::Term { pty, .. } => pty.foreground_name(),
            PaneKind::App(_) => None,
        }
        .or_else(|| pane.agent.as_ref().map(|a| a.preset.clone()))
        .unwrap_or_else(|| pane.display_name());
        if let Some(p) = self.panes.get_mut(&id) {
            p.noticed = true;
        }
        let message = match (title.is_empty(), body.is_empty()) {
            (false, false) => format!("{title}: {body}"),
            (false, true) => title.to_owned(),
            _ => body.to_owned(),
        };
        self.needs_you(id, &who, &message);
    }

    /// What `termos agent event` reported from an agent CLI's hook.
    pub fn agent_event(&mut self, ev: AgentEvent) -> Result<(), String> {
        let asks = ev.kind == EventKind::NeedsYou;
        let question = asks.then(|| (Question::new(Asks::Other, &ev.message), None));
        self.agent_says(ev, question)
    }

    /// The same; `question`: what it asks, when it does, and how its hook
    /// waits for the answer.
    pub(super) fn agent_says(
        &mut self,
        ev: AgentEvent,
        question: Option<(Question, Option<Hold>)>,
    ) -> Result<(), String> {
        let id = PaneId(ev.pane);
        let Some(pane) = self.panes.get_mut(&id) else {
            return Err(format!("no pane {id}"));
        };
        if pane.ended().is_some() {
            // A hook that was slower than its program: nobody would take
            // back what it says.
            return Err(format!("the program in pane {id} has ended"));
        }
        // A reminder says less than what is there already, and is about that.
        // What a subagent does belongs to the turn it works for.
        if (ev.reminder && pane.heard.is_open()) || (ev.of_subagent && question.is_none()) {
            return Ok(());
        }
        // `claude -p` in a command of the agent here has its environment, and
        // so its pane. The agent goes on, and what it says counts; but what
        // is asked in the pane is for the user, whoever asks.
        if Self::is_inside(pane, &ev) {
            if let Some((question, hold)) = question {
                pane.answering = false;
                pane.heard.asks(question, &ev, hold);
                self.needs_you(id, &ev.cli, &ev.message);
            } else {
                pane.heard.goes_on(&ev);
            }
            return Ok(());
        }
        // Remember the CLI and its conversation, for restoring it.
        let hooked = pane.hooked.get_or_insert_with(|| Hooked {
            cli: ev.cli.clone(),
            account: None,
            conversation: None,
            cwd: None,
            running: true,
            group: None,
            pid: None,
        });
        let asked = pane.heard.is_open();
        // A conversation that was shortened starts again in the middle of a
        // turn, and is the same agent.
        let goes_on = ev.kind == EventKind::Started
            && hooked.running
            && hooked.cli == ev.cli
            && hooked.conversation.is_some()
            && hooked.conversation == ev.conversation;
        if (hooked.cli != ev.cli || ev.kind == EventKind::Started) && !goes_on {
            pane.heard = Heard::nothing();
            *hooked = Hooked {
                cli: ev.cli.clone(),
                account: None,
                conversation: None,
                cwd: None,
                running: true,
                group: None,
                pid: None,
            };
        }
        if ev.conversation.is_some() {
            hooked.conversation.clone_from(&ev.conversation);
        }
        if ev.account.is_some() {
            hooked.account.clone_from(&ev.account);
        }
        if ev.cwd.is_some() {
            hooked.cwd.clone_from(&ev.cwd);
        }
        if ev.pid.is_some() {
            hooked.pid = ev.pid;
        }
        hooked.running = ev.kind != EventKind::Ended;
        // To know it by. In the background it does not have the terminal.
        if let PaneKind::Term { pty, .. } = &pane.kind
            && (pane.own_program
                || !pty.own_program_in_front()
                || pty.foreground_name().is_some_and(|n| !ask::is_shell(&n)))
        {
            hooked.group = pty.foreground_group();
            // One agent can start another in its pane: they share the group.
            // Windows has none, so there it is a new conversation's start.
            let known = pane.agent_since.is_some_and(|(group, _)| {
                group == hooked.group && (group.is_some() || ev.kind != EventKind::Started)
            });
            if !known {
                pane.agent_since = Some((hooked.group, unix_millis()));
            }
        }
        // `claude -p` says goodbye as soon as its turn is over: that stays
        // marked until the user has seen it.
        let was_over = !std::mem::take(&mut pane.noticed)
            && matches!(pane.heard.turn, Turn::Finished | Turn::Failed);
        if ev.kind == EventKind::Started {
            pane.draft = false;
        }
        pane.answering = false;
        pane.heard.sent = false;
        if matches!(ev.kind, EventKind::Failed | EventKind::Done) {
            pane.told = Some((Instant::now(), ev.kind == EventKind::Failed));
        }
        if !goes_on {
            if ev.kind == EventKind::Working && Self::has_stopped(pane) {
                // The turn before was stopped, though no hook said so.
                pane.heard.since = Instant::now();
            }
            pane.heard.turn_is(match ev.kind {
                // A question comes in the middle of a turn.
                EventKind::Working | EventKind::NeedsYou => Turn::Working,
                EventKind::Done => Turn::Finished,
                EventKind::Failed => Turn::Failed,
                EventKind::Idle | EventKind::Started | EventKind::Ended => Turn::Idle,
            });
        }
        if let Some((question, hold)) = question {
            pane.heard.asks(question, &ev, hold);
        } else {
            pane.heard.asked = None;
            pane.heard.unanswered = false;
            pane.heard.goes_on(&ev);
        }
        if ev.kind != EventKind::NeedsYou {
            pane.said = ev
                .said
                .as_deref()
                .filter(|s| ev.kind == EventKind::Done && !s.trim().is_empty())
                .map(std::sync::Arc::from);
        }
        // A question that is still open, of another agent in this pane or of a
        // part of its work, is more than what this one says.
        let still_asks = ev.kind != EventKind::NeedsYou && Self::awaits(pane);
        let message = said(&ev.message);
        match ev.kind {
            _ if still_asks => {}
            // The program said so itself a moment ago: only as loud a mark.
            EventKind::Failed if self.panes.get(&id).is_some_and(Self::has_told_failure) => {
                if let Some(a) = self.panes.get_mut(&id).and_then(|p| p.attention.as_mut()) {
                    a.need = Need::You;
                    a.message = message;
                }
                self.dirty = true;
            }
            EventKind::NeedsYou | EventKind::Failed => self.needs_you(id, &ev.cli, &message),
            EventKind::Done => self.turn_done(id, &ev.cli, &message),
            EventKind::Ended if was_over => {}
            EventKind::Working | EventKind::Idle | EventKind::Ended => {
                if let Some(p) = self.panes.get_mut(&id)
                    && p.attention.take().is_some()
                {
                    self.dirty = true;
                }
            }
            // What was asked before is over with it.
            EventKind::Started if asked => {
                let mark = self.panes.get_mut(&id).map(|p| &mut p.attention);
                let mark = mark.and_then(|m| m.take_if(|a| a.need == Need::You));
                self.dirty |= mark.is_some();
            }
            EventKind::Started => {}
        }
        self.tell_reviews();
        Ok(())
    }

    /// Whether `ev` is of an agent that the one in this pane has started. In
    /// the middle of a turn a conversation does not become another one, and
    /// one that ends says so. Of Codex the second is not known: there the
    /// newest counts.
    pub(super) fn is_inside(p: &super::Pane, ev: &AgentEvent) -> bool {
        p.heard.turn == Turn::Working
            && Self::has_terminal(p)
            && p.hooked.as_ref().is_some_and(|h| {
                h.cli != "codex"
                    && h.conversation.is_some()
                    && ev.conversation.is_some()
                    && h.conversation != ev.conversation
            })
    }

    /// The panes in which an agent runs whose hooks were heard, each with the
    /// time since when it is that one (Unix milliseconds).
    pub fn agents_running(&self) -> Vec<(PaneId, i64)> {
        let running = |id: PaneId, p: &super::Pane, group: Option<u32>| match &p.kind {
            // Also when another that it had started has said goodbye.
            PaneKind::Term { pty, .. } if group.is_some() => pty.foreground_group() == group,
            _ => self.agent_in(id).is_some(),
        };
        self.panes
            .iter()
            .filter_map(|(id, p)| {
                let (group, since) = p.agent_since?;
                running(*id, p, group).then_some((*id, since))
            })
            .collect()
    }

    /// The user did something in the app window `id`: they have seen what it
    /// wanted.
    pub(super) fn seen_app(&mut self, id: PaneId) {
        if let Some(p) = self.panes.get_mut(&id) {
            self.dirty |= p.attention.take().is_some();
            if let PaneKind::App(app) = &mut p.kind {
                app.seen();
            }
        }
    }

    /// The app window `id` woke, or the user did something in it
    /// (`by_user`): announces what it wants, once, and takes the mark away
    /// when it no longer does (D-132). In the window the user is in it is
    /// only marked, without a toast.
    pub(super) fn app_attention(&mut self, id: PaneId, by_user: bool) {
        // While a client's input is handled it is not in `clients`.
        let looking = self.focused() == Some(id) && (by_user || self.pane_seen(id));
        let Some(pane) = self.panes.get_mut(&id) else {
            return;
        };
        let PaneKind::App(app) = &pane.kind else {
            return;
        };
        let now = app.attention();
        if pane.app_attention == now {
            return;
        }
        pane.app_attention.clone_from(&now);
        if matches!(now, Some(AppAttention::Done(_))) {
            pane.told = Some((Instant::now(), false));
        }
        let who = app.title();
        let agent = app.works_in().is_some();
        let had = pane.attention.take().is_some();
        self.dirty |= had;
        match now {
            Some(AppAttention::Done(_)) if looking => self.seen_app(id),
            Some(AppAttention::NeedsYou(m) | AppAttention::Failed(m)) if looking => {
                pane.attention = Some(Attention {
                    need: Need::You,
                    since: Instant::now(),
                    who,
                    message: said(&m),
                });
                self.dirty = true;
            }
            Some(AppAttention::NeedsYou(m) | AppAttention::Failed(m)) => {
                self.needs_you(id, &who, &m);
            }
            Some(AppAttention::Done(m)) => {
                self.turn_done(id, &who, &said(&m));
            }
            None => {}
        }
        if agent {
            self.tell_reviews();
        }
    }

    /// `id` waits for the user: loud (D-115).
    pub(super) fn needs_you(&mut self, id: PaneId, who: &str, message: &str) {
        let message = said(message);
        let Some(pane) = self.panes.get_mut(&id) else {
            return;
        };
        if let Some(a) = pane.attention.as_mut().filter(|a| a.need == Need::You) {
            // Still waiting: the newer message, no second toast.
            a.message = message;
            self.dirty = true;
            return;
        }
        pane.attention = Some(Attention {
            need: Need::You,
            since: Instant::now(),
            who: who.to_owned(),
            message: message.clone(),
        });
        let place = self.place_of(id);
        self.call_user(who, &place, &message);
    }

    /// Says loudly that `who` needs the user.
    pub(super) fn call_user(&mut self, who: &str, place: &str, message: &str) {
        let text = if message.is_empty() {
            format!("{who} in {place} needs you")
        } else {
            format!("{who} in {place} needs you: {message}")
        };
        self.notify(Level::Warn, text);
        if self.config.notifications.system {
            self.outbox.push((
                None,
                ServerMsg::Notify {
                    title: format!("{who} needs you"),
                    body: if message.is_empty() {
                        place.to_owned()
                    } else {
                        format!("{message} ({place})")
                    },
                },
            ));
        }
    }

    /// `id` finished a turn: quiet, a tab badge and a center entry
    /// (D-115).
    fn turn_done(&mut self, id: PaneId, who: &str, message: &str) {
        let place = self.place_of(id);
        let Some(pane) = self.panes.get_mut(&id) else {
            return;
        };
        pane.attention = Some(Attention {
            need: Need::Done,
            since: Instant::now(),
            who: who.to_owned(),
            message: message.to_owned(),
        });
        self.notes.record(
            Level::Info,
            if message.is_empty() {
                format!("{who} in {place} finished")
            } else {
                format!("{who} in {place} finished: {message}")
            },
        );
        self.dirty = true;
    }

    /// Whether some client is looking at `id`: it is on the active
    /// workspace and a client's terminal has focus.
    pub(super) fn pane_seen(&self, id: PaneId) -> bool {
        let focused = self
            .clients
            .values()
            .chain(self.current.map(|_| &self.ui))
            .any(|ui| ui.focused);
        focused && self.placement().visible().contains(&id)
    }

    /// The command line of block `block` in `id`, as typed.
    fn block_command(&self, id: PaneId, block: u64) -> Option<String> {
        match &self.panes.get(&id)?.kind {
            PaneKind::Term { vt, .. } => vt
                .blocks()
                .into_iter()
                .find(|b| b.id == block)
                .map(|b| b.command.trim().to_owned())
                .filter(|c| !c.is_empty()),
            PaneKind::App(_) => None,
        }
    }

    /// The shell said a command finished in `id` (OSC 133 `D`, D-118): a
    /// long one where no one is looking, or one asked for with
    /// `pane.notify-when-done`, is announced.
    pub(super) fn command_finished(&mut self, id: PaneId, f: termos_term::blocks::Finished) {
        self.remember_place(id, f.block);
        // An agent that was this command, or a part of it, has ended. One
        // that still has the terminal printed the marks itself.
        if !self.panes.get(&id).is_some_and(Self::has_terminal) {
            self.agent_left(id);
        }
        let asked = self.armed.remove(&id).is_some();
        let limit = self.config.notifications.long_command;
        let long = limit > 0 && f.ran >= Duration::from_secs(limit);
        if !asked && !(long && !self.pane_seen(id)) {
            return;
        }
        // An agent run as a command (`claude -p`): its own hooks just said
        // how its turn ended, loud or quiet as that is (D-115). Not when it
        // was one step of a longer command, or that failed all the same.
        let ended_well = f.exit.is_none_or(|e| e == 0);
        let told = self.panes.get(&id).and_then(|p| p.told);
        if !asked && told.is_some_and(|(t, bad)| t.elapsed() <= JUST_NOW && (bad || ended_well)) {
            return;
        }
        let command = self.block_command(id, f.block);
        // `tos notify --when-done` typed on its own asks about the next
        // command, not itself.
        if asked && command.as_deref().is_some_and(is_arming) {
            self.armed.insert(id, None);
            return;
        }
        self.announce_done(id, command.as_deref(), f.exit, Some(f.ran));
    }

    /// Tells the user a command in `id` finished: a tick or a cross on its
    /// tab, a toast and a center entry; a failure also as a system
    /// notification where the terminal shows them.
    pub(super) fn announce_done(
        &mut self,
        id: PaneId,
        command: Option<&str>,
        exit: Option<i32>,
        ran: Option<Duration>,
    ) {
        let place = self.place_of(id);
        // Masked before it is cut: a key can be known by its length.
        let what = command.map_or_else(
            || "a command".to_owned(),
            |c| {
                let c = termos_core::redact::Redactor::new().command(c);
                format!("`{}`", attention::short(&c, COMMAND_CHARS))
            },
        );
        let after = ran
            .map(|d| format!(" after {}", took(d)))
            .unwrap_or_default();
        let failed = exit.is_some_and(|e| e != 0);
        let text = match exit {
            Some(code) if code != 0 => format!("{what} in {place} failed ({code}){after}"),
            _ => format!("{what} in {place} finished{after}"),
        };
        let Some(pane) = self.panes.get_mut(&id) else {
            return;
        };
        let who = match &pane.kind {
            PaneKind::Term { pty, .. } => pty.foreground_name(),
            PaneKind::App(_) => None,
        }
        .unwrap_or_else(|| pane.display_name());
        // An agent waiting for the user stays the louder mark.
        if pane.attention.as_ref().is_none_or(|a| a.need != Need::You) {
            pane.attention = Some(Attention {
                need: if failed { Need::Failed } else { Need::Done },
                since: Instant::now(),
                who,
                message: text.clone(),
            });
        }
        self.notify(if failed { Level::Warn } else { Level::Info }, text);
        if failed && self.config.notifications.system {
            self.outbox.push((
                None,
                ServerMsg::Notify {
                    title: format!("{what} failed"),
                    body: format!("in {place}{after}"),
                },
            ));
        }
    }

    /// `pane.notify-when-done`: the focused pane's next command is
    /// announced, however long it runs.
    pub(super) fn arm_when_done(&mut self) {
        let Some(id) = self.focused() else {
            return;
        };
        if !matches!(
            self.panes.get(&id).map(|p| &p.kind),
            Some(PaneKind::Term { .. })
        ) {
            self.notify(Level::Info, "only terminal panes run commands");
            return;
        }
        self.armed.insert(id, None);
        let place = self.place_of(id);
        self.notify(
            Level::Info,
            format!("TermOS will tell you when the command in {place} finishes"),
        );
    }

    /// Output from an armed pane: without shell integration, it counts as
    /// done once quiet for [`QUIET`].
    pub(super) fn armed_output(&mut self, id: PaneId) {
        let integrated = match self.panes.get(&id).map(|p| &p.kind) {
            Some(PaneKind::Term { vt, .. }) => vt.command_running().is_some(),
            _ => return,
        };
        if let Some(quiet) = self.armed.get_mut(&id) {
            *quiet = (!integrated).then(|| Instant::now() + QUIET);
        }
    }

    /// When the next armed pane goes quiet.
    pub(super) fn armed_deadline(&self) -> Option<Instant> {
        self.armed.values().flatten().min().copied()
    }

    /// Armed panes that have gone quiet are announced.
    pub(super) fn armed_timer(&mut self, now: Instant) {
        let quiet: Vec<PaneId> = self
            .armed
            .iter()
            .filter(|(_, d)| d.is_some_and(|d| d <= now))
            .map(|(id, _)| *id)
            .collect();
        for id in quiet {
            self.armed.remove(&id);
            let place = self.place_of(id);
            let Some(pane) = self.panes.get_mut(&id) else {
                continue;
            };
            if pane.attention.as_ref().is_none_or(|a| a.need != Need::You) {
                pane.attention = Some(Attention {
                    need: Need::Done,
                    since: now,
                    who: pane.display_name(),
                    message: String::new(),
                });
            }
            self.notify(
                Level::Info,
                format!("{place} has been quiet for {}", took(QUIET)),
            );
        }
    }

    /// The panes of this session that are marked, those that need the user
    /// first, then the oldest.
    pub fn waiting(&self) -> Vec<(PaneId, Attention)> {
        let mut list: Vec<(PaneId, Attention)> = self
            .panes
            .values()
            .filter_map(|p| p.attention.clone().map(|a| (p.id, a)))
            .collect();
        list.sort_by_key(|(id, a)| (a.need != Need::You, a.since, id.0));
        list
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_bare_arming_command_waits_for_the_next() {
        assert!(is_arming("tos notify  --when-done "));
        assert!(!is_arming("tos notify --when-done; make"));
        assert!(!is_arming("make"));
    }

    #[test]
    fn durations_read_as_people_say_them() {
        assert_eq!(took(Duration::from_secs(45)), "45s");
        assert_eq!(took(Duration::from_secs(192)), "3m12s");
        assert_eq!(took(Duration::from_secs(3720)), "1h02m");
    }
}
