// SPDX-License-Identifier: GPL-3.0-or-later
//! What TermOS tells the world around it of its agents: the terminal a client
//! runs in, how the most urgent one stands (OSC 7501, when that terminal said
//! that it reads this), and the image's console, whether one is at work: on
//! battery it does not suspend then (`[power] agent-hours`).
//!
//! In TermOS's own words: which agent, where, and how it stands, never what it
//! says.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use termos_core::agents::{Asks, Kind, State, order};
use termos_core::ids::ClientId;
use termos_core::proto::ServerMsg;
use termos_core::redact::title;
use termos_core::status::{self, Status};

use super::{Conn, Server, SessionKey};
use crate::desktop::{CONSOLE_TERM, Urgent};

/// A client is told at most this often: what a program says of itself can
/// change at any rate, and the way to a client can be slow.
const EVERY: Duration = Duration::from_millis(250);

/// What one client was told.
#[derive(Debug, Default)]
pub(super) struct Told {
    /// Of which agent; the outer `None`: of nothing yet. What the terminal
    /// was left with before is not known then.
    of: Option<Option<Urgent>>,
    keeps_awake: bool,
    at: Option<Instant>,
    /// There is something new, but the last word is too fresh.
    due: Option<Instant>,
}

impl Told {
    pub(super) fn due(&self) -> Option<Instant> {
        self.due
    }
}

fn is_console(c: &Conn) -> bool {
    c.caps.term == CONSOLE_TERM
}

/// How TermOS says it. `None`: there is nothing to say of one at rest.
fn in_words(u: &Urgent) -> Option<Status> {
    let (state, how) = match u.state {
        State::Asks => (status::State::Blocked, "needs you"),
        State::Failed => (status::State::Error, "failed"),
        State::Finished { seen: false } => (status::State::Done, "finished"),
        State::Working { .. } => (status::State::Working, "is working"),
        State::Finished { seen: true } | State::Idle | State::Unknown => return None,
    };
    let kind = match u.asks {
        Some(Asks::Permission | Asks::Address) => Some(status::Kind::Permission),
        Some(Asks::Question | Asks::Plan) => Some(status::Kind::Question),
        Some(Asks::SignIn) => Some(status::Kind::Auth),
        Some(Asks::Other) | None => None,
    };
    Some(Status {
        state,
        kind,
        progress: match u.state {
            State::Working { progress } => progress,
            _ => None,
        },
        // Names of windows are in it, which programs give.
        text: title(&format!("{} in {} {how}", u.who, u.place)),
    })
}

impl Server {
    /// Tells every client that can use it what is new.
    pub(super) fn tell_outside(&mut self) {
        let ids: Vec<ClientId> = self
            .clients
            .iter()
            .filter(|(_, c)| c.ready && !c.watches && (c.caps.program_status || is_console(c)))
            .map(|(id, _)| *id)
            .collect();
        if ids.is_empty() {
            return;
        }
        let works = self.an_agent_works();
        let now = Instant::now();
        for id in ids {
            let first = self.most_urgent_for(id);
            let Some(c) = self.clients.get_mut(&id) else {
                continue;
            };
            let news = c.caps.program_status && c.told.of.as_ref() != Some(&first);
            let awake = is_console(c) && c.told.keeps_awake != works;
            c.told.due = None;
            if !news && !awake {
                continue;
            }
            let next = c.told.at.map(|t| t + EVERY);
            if next.is_some_and(|t| t > now) {
                c.told.due = next;
                continue;
            }
            c.told.at = Some(now);
            if news {
                let says = first.as_ref().and_then(in_words);
                let _ = c.tx.send(ServerMsg::Status(says));
                c.told.of = Some(first);
            }
            if awake {
                let _ = c.tx.send(ServerMsg::KeepAwake(works));
                c.told.keeps_awake = works;
            }
        }
    }

    /// Whether an agent is in the middle of a turn, in any session: TermOS's
    /// own, the harness's, or a CLI in a pane.
    fn an_agent_works(&self) -> bool {
        let rows = self.opts.agents.rows();
        let own = rows.iter().any(|r| {
            matches!(r.kind, Kind::Own | Kind::Plan | Kind::Task { .. })
                && matches!(r.state, State::Working { .. })
        });
        own || self.sessions.values().any(|e| e.desktop.agent_works())
    }

    /// The agent a client's terminal should know of: of its session, and of
    /// those no other client shows. Nobody else would tell of them.
    fn most_urgent_for(&self, client: ClientId) -> Option<Urgent> {
        let here = self.clients.get(&client)?.session;
        let shown: HashSet<SessionKey> = self
            .clients
            .iter()
            .filter(|(id, c)| **id != client && !c.watches)
            .map(|(_, c)| c.session)
            .collect();
        self.sessions
            .iter()
            .filter(|(k, _)| **k == here || !shown.contains(*k))
            .filter_map(|(k, e)| Some((*k == here, e.desktop.name(), e.desktop.most_urgent()?)))
            .min_by(|(_, _, (a, x)), (_, _, (b, y))| order((x.state, *a), (y.state, *b)))
            .map(|(is_here, session, (_, mut first))| {
                if !is_here {
                    first.place = format!("{} of session {session}", first.place);
                }
                first
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_says_which_agent_and_never_what_it_says() {
        let mut u = Urgent {
            who: "claude".into(),
            state: State::Asks,
            asks: Some(Asks::Permission),
            place: "1:api\u{202e}".into(),
        };
        let says = |u: &Urgent| in_words(u).map(|s| (s.state, s.kind, s.progress, s.text));
        assert_eq!(
            says(&u),
            Some((
                status::State::Blocked,
                Some(status::Kind::Permission),
                None,
                "claude in 1:api needs you".into()
            ))
        );
        u.asks = None;
        u.state = State::Working { progress: Some(42) };
        assert_eq!(
            says(&u),
            Some((
                status::State::Working,
                None,
                Some(42),
                "claude in 1:api is working".into()
            ))
        );
        u.state = State::Finished { seen: true };
        assert_eq!(says(&u), None);
    }
}
