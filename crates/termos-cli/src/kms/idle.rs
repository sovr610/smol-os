// SPDX-License-Identifier: GPL-3.0-or-later
//! When the console looks whether an idle machine should suspend, and what an
//! agent at work changes about that (`[power] agent-hours`).
//!
//! It decides only this: the lid, a low battery and Suspend itself do not ask
//! here, and the screen locks as always.

use std::time::{Duration, Instant};

/// The user's last sign of life, and what the server says of its agents.
#[derive(Debug, Clone, Copy)]
pub(super) struct Idle {
    pub(super) last_input: Instant,
    /// When it was looked at last.
    looked: Instant,
    agent_works: bool,
}

impl Idle {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            last_input: now,
            looked: now,
            agent_works: false,
        }
    }

    /// The machine was asleep: everything starts again.
    pub(super) fn woke(&mut self, now: Instant) {
        self.last_input = now;
        self.looked = now;
    }

    /// When to look, with a suspend `after` this long without input.
    pub(super) fn next_look(&self, after: Duration) -> Instant {
        self.last_input.max(self.looked) + after
    }

    /// Whether an agent keeps the machine awake: for `hold` at most since the
    /// last input, however often it begins anew.
    fn is_held(&self, now: Instant, hold: Duration) -> bool {
        self.agent_works && now < self.last_input + hold
    }

    /// It is time to look: whether to suspend now, on battery.
    pub(super) fn is_over(&mut self, now: Instant, hold: Duration) -> bool {
        self.looked = now;
        !self.is_held(now, hold)
    }

    /// An agent is at work, or none any more. The user then has the usual
    /// time to come back and see what it did.
    pub(super) fn agent_works(&mut self, works: bool, now: Instant, hold: Duration) {
        if !works && self.is_held(now, hold) {
            self.looked = now;
        }
        self.agent_works = works;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINUTE: Duration = Duration::from_secs(60);
    const AFTER: Duration = Duration::from_secs(20 * 60);
    const HOLD: Duration = Duration::from_secs(2 * 60 * 60);

    /// Runs the timer from `idle.next_look` on until it suspends: after how
    /// many minutes. `works`: from which minute on an agent works, or not.
    fn suspends_after(hold: Duration, works: &[(u32, bool)]) -> u128 {
        let start = Instant::now();
        let mut idle = Idle::new(start);
        let mut changes = works.iter().peekable();
        loop {
            let look = idle.next_look(AFTER);
            if let Some((at, works)) = changes.next_if(|(at, _)| start + MINUTE * *at <= look) {
                idle.agent_works(*works, start + MINUTE * *at, hold);
            } else if idle.is_over(look, hold) {
                return (look - start).as_secs() as u128 / 60;
            }
        }
    }

    #[test]
    fn an_agent_at_work_holds_it_back_but_not_for_ever() {
        assert_eq!(suspends_after(HOLD, &[]), 20);
        // Two hours without input at most.
        assert_eq!(suspends_after(HOLD, &[(1, true)]), 120);
        // It is done after half an hour: the usual time from then.
        assert_eq!(suspends_after(HOLD, &[(1, true), (30, false)]), 50);
        // One that begins again and again is held against the last input, too.
        let flips: Vec<(u32, bool)> = (1..600).map(|m| (m, m % 2 == 1)).collect();
        let after = suspends_after(HOLD, &flips);
        assert!((120..=140).contains(&after), "{after}");
        // Switched off.
        assert_eq!(suspends_after(Duration::ZERO, &[(1, true)]), 20);
        // Late: it began when the machine was about to suspend.
        assert_eq!(suspends_after(HOLD, &[(19, true), (21, false)]), 41);
    }

    #[test]
    fn input_starts_the_time_again() {
        let start = Instant::now();
        let mut idle = Idle::new(start);
        idle.agent_works(true, start, HOLD);
        idle.last_input = start + HOLD;
        let look = idle.next_look(AFTER);
        assert_eq!(look, start + HOLD + AFTER);
        assert!(!idle.is_over(look, HOLD));
        idle.woke(look);
        assert_eq!(idle.next_look(AFTER), look + AFTER);
    }
}
