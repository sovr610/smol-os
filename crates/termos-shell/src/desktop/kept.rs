// SPDX-License-Identifier: GPL-3.0-or-later
//! Panes that others open (`pane.open`): where they go without disturbing
//! the user, and those that stay after their program has ended, with its
//! exit status, until somebody closes them or another one takes their place.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use termos_core::ids::PaneId;
use termos_core::redact::Redactor;
use termos_core::runs::RunLogs;
use termos_term::vt::VtBackend;
use termos_wm::workspace::SplitHow;

use super::{Desktop, Pane, PaneKind};
use crate::attention::Need;

/// The most panes that stay, for each pane they were opened from.
const MOST: usize = 8;

/// What `pane.open` asks for.
#[derive(Default)]
pub struct Opening {
    pub argv: Vec<String>,
    /// `right`, `down`, `auto` or `float`.
    pub place: String,
    pub cwd: Option<PathBuf>,
    /// The pane it is opened from, and beside; `None`: the focused one.
    pub from: Option<PaneId>,
    /// More environment variables for it.
    pub env: Vec<(String, String)>,
    /// It stays when its program has ended.
    pub keep: bool,
    /// The user is not taken there: the focus, the workspace and a zoom stay
    /// as they are.
    pub quiet: bool,
    /// All it prints is kept as the output of a run, of this command line.
    pub log: Option<String>,
}

impl std::fmt::Debug for Opening {
    // A command and its environment can hold keys (D-017).
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Opening")
            .field("place", &self.place)
            .field("from", &self.from)
            .field("keep", &self.keep)
            .field("quiet", &self.quiet)
            .finish_non_exhaustive()
    }
}

/// A pane that was opened.
#[derive(Debug)]
pub struct Opened {
    pub pane: PaneId,
    /// The run whose output is kept ([`termos_core::runs`]).
    pub run: Option<String>,
}

/// A pane that stays when its program has ended.
#[derive(Debug)]
pub(super) struct Kept {
    /// The pane it was opened from.
    from: Option<PaneId>,
    folder: Option<PathBuf>,
    started: Instant,
    ended: Option<Ended>,
    /// Somebody has read its text since.
    read: bool,
    run: Option<String>,
}

/// How the program of a pane that stayed has ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ended {
    /// `None`: the system did not say.
    pub exit: Option<u32>,
    pub ran: Duration,
}

impl Ended {
    pub(super) fn worked(&self) -> bool {
        self.exit == Some(0)
    }

    /// What its pane shows.
    pub(super) fn label(&self) -> String {
        match self.exit {
            Some(0) => " \u{2713} ended ".to_owned(),
            Some(n) => format!(" \u{2717} ended ({n}) "),
            None => " \u{2717} ended ".to_owned(),
        }
    }
}

impl Pane {
    /// How its program ended, if the pane stayed.
    pub fn ended(&self) -> Option<Ended> {
        self.kept.as_ref()?.ended
    }

    /// It was opened to run one command and to stay with its status. Whatever
    /// that prints, it cannot say itself that it has ended.
    pub(super) fn is_one_command(&self) -> bool {
        self.kept.is_some() && !self.marks
    }

    /// The run that its output is kept as, if the pane stays.
    pub fn run(&self) -> Option<&str> {
        self.kept.as_ref()?.run.as_deref()
    }
}

/// Back to a plain terminal: what a program had switched on (the mouse, the
/// keyboard, an update it did not finish) would go on without it.
fn calm(vt: &mut dyn VtBackend) {
    vt.advance(b"\x18\x1b\\");
    vt.advance(b"\x1b[?2026l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1004l\x1b[?2004l");
    vt.advance(b"\x1b[=0u\x1b[?25l");
    vt.flush_sync();
}

impl Desktop {
    /// Opens a program in a new pane, and says which. It stands beside the
    /// pane it is opened from, or floats: also where there is no space.
    pub fn open_program(&mut self, o: Opening) -> Result<Opened, String> {
        let how = match o.place.as_str() {
            "right" => Some(SplitHow::Right),
            "down" => Some(SplitHow::Down),
            "auto" => Some(SplitHow::Auto),
            "float" => None,
            other => return Err(format!("`{other}`: right, down, auto or float")),
        };
        let mut argv = o.argv.into_iter();
        let program = argv.next().ok_or("no command to run")?;
        let bad = |(k, v): &&(String, String)| {
            k.is_empty() || k.contains(['=', '\0']) || v.contains('\0')
        };
        if let Some((k, _)) = o.env.iter().find(bad) {
            return Err(format!("{k:?} cannot be set in an environment"));
        }
        if let Some(p) = o.from.filter(|p| self.session.find(*p).is_none()) {
            return Err(format!("no pane {p} in this session"));
        }
        let from = o.from.or_else(|| self.focused());
        let old = if o.keep { self.makes_room(from)? } else { None };
        if !o.quiet {
            self.focus_pane(o.from)?;
        }
        let area = self.layout_area();
        let cwd = o.cwd.or_else(|| self.folder_of(from?));
        let size = match how {
            Some(_) => (area.w / 2, area.h / 2),
            None => (area.w * 7 / 10, area.h * 7 / 10),
        };
        let name = std::path::Path::new(&program)
            .file_stem()
            .map(|n| n.to_string_lossy().into_owned());
        let log = o.log.map(|line| {
            let place = cwd.as_deref().unwrap_or(std::path::Path::new(""));
            RunLogs::new(&self.opts.paths.state_dir).start(&line, place, Redactor::new())
        });
        let run = log.as_ref().and_then(|l| l.id.clone());
        let program = Some((program, argv.collect()));
        let id = self
            .spawn_pane_with(cwd.clone(), size, program, o.env, log)
            .map_err(|e| format!("cannot start it: {e}"))?;
        if o.keep
            && let Some(p) = self.panes.get_mut(&id)
        {
            // Its program cannot be asked for its name later.
            p.title = name.unwrap_or_default();
            p.kept = Some(Kept {
                from,
                folder: cwd,
                started: Instant::now(),
                ended: None,
                read: false,
                run: run.clone(),
            });
        }
        // Where the old one was, nothing else has to move.
        let beside = from.and_then(|p| self.session.find(p));
        let taken = old
            .filter(|_| how == Some(SplitHow::Auto))
            .and_then(|old| Some((old, self.session.find(old)?)))
            .filter(|(_, ws)| beside.is_none_or(|b| b == *ws));
        if let Some((old, ws)) = taken {
            let ws = &mut self.session.workspaces[ws];
            ws.remap_panes(&mut |p| Some(if p == old { id } else { p }));
        }
        if let Some(old) = old {
            self.close_pane(old);
        }
        if taken.is_some() {
            if !o.quiet {
                self.focus_pane(Some(id))?;
            }
        } else if o.quiet {
            // Closing the old one can have moved the workspaces.
            let ws = from.and_then(|p| self.session.find(p));
            let ws = ws.unwrap_or_else(|| self.session.active_index());
            let ws = &mut self.session.workspaces[ws];
            if !how.is_some_and(|how| ws.add_beside(id, from, how, area)) {
                ws.add_float_behind(id, area);
            }
        } else {
            let ws = self.session.active_mut();
            if !how.is_some_and(|how| ws.add_split(id, how, area)) {
                ws.add_float(id, area);
                self.animate(crate::anim::Kind::FloatOpen(id), Instant::now());
            }
        }
        self.layout_changed = true;
        self.dirty = true;
        Ok(Opened { pane: id, run })
    }

    /// Which pane goes when another one that stays is opened from `from`: the
    /// first that was read, also of a pane that is closed, whose own next one
    /// never comes. When there are too many also one that nobody has read,
    /// but not one that failed.
    fn makes_room(&self, from: Option<PaneId>) -> Result<Option<PaneId>, String> {
        let kept = || {
            let all = self.panes.iter();
            all.filter_map(|(id, p)| Some((*id, p.kept.as_ref()?)))
        };
        let mine = |k: &Kept| k.from == from;
        let alone = |k: &Kept| k.from.is_some_and(|p| !self.panes.contains_key(&p));
        // Not from under the user's eyes, nor where they left the focus in
        // another workspace: what they type there would go to the new one.
        let over = || {
            let all = &self.session.workspaces;
            let free = |id: PaneId| !all.iter().any(|ws| ws.focus() == Some(id));
            kept().filter(move |(id, k)| k.ended.is_some() && free(*id))
        };
        let read = over().find(|(_, k)| k.read && (mine(k) || alone(k)));
        if let Some((id, _)) = read {
            return Ok(Some(id));
        }
        if kept().filter(|(_, k)| mine(k)).count() < MOST {
            return Ok(None);
        }
        let worked = over().find(|(_, k)| mine(k) && k.ended.is_some_and(|e| e.worked()));
        match worked {
            Some((id, _)) => Ok(Some(id)),
            None => Err(format!(
                "{MOST} panes that were opened from here are still there: programs that run, or that failed and were not read. Read one that failed, or close one"
            )),
        }
    }

    /// The program of `id` has ended. Whether its pane stays.
    pub(super) fn stays(&mut self, id: PaneId, exit: Option<u32>) -> bool {
        let Some(p) = self.panes.get_mut(&id) else {
            return false;
        };
        let (Some(kept), PaneKind::Term { vt, pty }) = (&mut p.kept, &mut p.kind) else {
            return false;
        };
        let ended = Ended {
            exit,
            ran: kept.started.elapsed(),
        };
        kept.ended = Some(ended);
        pty.release();
        calm(vt.as_mut());
        if p.cwd.is_none() {
            p.cwd.clone_from(&kept.folder);
        }
        // Nobody is there any more to hear an answer.
        p.attention.take_if(|a| a.need == Need::You);
        p.reported.ended(pty.foreground_group());
        self.program_said(id);
        self.agent_left(id);
        self.sync.remove(&id);
        self.stop_recording(id);
        if self.armed.remove(&id).is_some() {
            let exit = exit.and_then(|e| i32::try_from(e).ok());
            self.announce_done(id, None, exit, Some(ended.ran));
        }
        self.layout_changed = true;
        self.dirty = true;
        true
    }

    /// Somebody has read the text of `id`.
    pub fn was_read(&mut self, id: PaneId) {
        if let Some(k) = self.panes.get_mut(&id).and_then(|p| p.kept.as_mut()) {
            k.read = k.ended.is_some();
        }
    }
}
