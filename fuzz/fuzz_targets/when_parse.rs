// SPDX-License-Identifier: GPL-3.0-or-later
//! The time that a user writes for a plan (D-180): any text is a time within a
//! year or an error, never a panic.
#![no_main]

use libfuzzer_sys::fuzz_target;
use termos_harness::kept::Start;
use termos_harness::when;

fuzz_target!(|data: &[u8]| {
    let text = String::from_utf8_lossy(data);
    let now: jiff::ZonedDateTime = "2026-10-24T22:00:00+02:00[Europe/Berlin]"
        .parse()
        .expect("a time");
    if let Ok(Start::At(at)) = when::parse(&text, &now) {
        let left = at - now.timestamp().as_second();
        assert!((0..=366 * 24 * 3600).contains(&left));
        let _ = when::at(at);
    }
});
