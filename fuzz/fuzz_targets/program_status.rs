// SPDX-License-Identifier: GPL-3.0-or-later
//! What programs say they are doing (OSC 7501): bodies, separated by NUL,
//! taken in one after the other. Reading never panics; what comes out stays
//! within its limits and hides nothing; a report with a bad id never stands
//! for the program itself; and what is written reads the same.
#![no_main]

use libfuzzer_sys::fuzz_target;
use termos_term::program_status::{
    self, MAX_BODY, MAX_MSG, MAX_RECORDS, MAX_TITLE, Message, Records, State,
};

fn check(text: &Option<String>, most: usize) {
    if let Some(t) = text {
        assert!(!t.is_empty() && t.len() <= most);
        let hidden = |c: char| {
            c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2028}' | '\u{2029}')
        };
        assert!(!t.chars().any(hidden), "{t:?}");
    }
}

fuzz_target!(|data: &[u8]| {
    let mut records = Records::default();
    for body in data.split(|b| *b == 0) {
        let Some(message) = program_status::parse(body) else {
            continue;
        };
        assert!(body.len() <= MAX_BODY);
        if let Message::Set(_, r) = &message {
            check(&r.title, MAX_TITLE);
            check(&r.msg, MAX_MSG);
            assert!(r.app.as_ref().is_none_or(|a| (1..=32).contains(&a.len())));
            assert!(r.progress.is_none_or(|p| p <= 100));
            assert!(r.kind.is_none() || r.state == State::Blocked);
        }
        if matches!(message, Message::Clear(None) | Message::Set(None, _)) {
            // Whatever has a value under `id` speaks of a part, or of nothing.
            let id = |pair: &[u8]| {
                let at = pair.iter().position(|b| *b == b'=')?;
                (pair[..at].trim_ascii() == b"id").then_some(())
            };
            assert!(body.split(|b| *b == b':').all(|p| id(p).is_none()));
        }
        let written = message.sequence();
        let inner = written
            .strip_prefix("\x1b]7501;")
            .and_then(|w| w.strip_suffix("\x1b\\"))
            .expect("a whole sequence");
        assert!(!inner.contains(char::is_control));
        assert_eq!(program_status::parse(inner.as_bytes()).as_ref(), Some(&message));
        records.apply(message);
        assert!(records.len() <= MAX_RECORDS);
        records.is_news();
        assert!(!records.is_news(), "said once");
        if let Some(sum) = records.sum() {
            check(&sum.msg, MAX_MSG);
        }
    }
    if records.failures_seen() {
        assert!(!records.failures_seen(), "none is left");
    }
    records.ended();
    assert!(records.sum().is_none_or(|r| matches!(r.state, State::Done | State::Error)));
});
