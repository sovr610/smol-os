// SPDX-License-Identifier: GPL-3.0-or-later
//! What a page in a browser sends (D-184): messages over its live connection,
//! the names it asks for, and where its notifications shall go. Nothing
//! panics, no size gets out of bounds, and no name leads past the checks.
#![no_main]

use libfuzzer_sys::fuzz_target;
use termos_core::proto::ClientMsg;
use termos_web::{names, push, wire};

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    if let Some(msg) = wire::from_page(text) {
        match wire::input(&msg) {
            Some(ClientMsg::Resize { cols, rows }) => {
                assert!((10..=500).contains(&cols) && (4..=300).contains(&rows));
            }
            Some(ClientMsg::Hello { .. } | ClientMsg::Command(_) | ClientMsg::Bye) => {
                panic!("a page cannot send that");
            }
            _ => {}
        }
    }
    let name = names::device_name(text);
    assert!(name.len() < 40 && !name.chars().any(char::is_control));
    if names::is_loopback(text) {
        assert!(names::is_ours(text, &[]));
    }
    if names::is_same_origin(Some(text), "box.ts.net", &[]) {
        let host = text.split("://").nth(1).unwrap_or_default();
        assert!(host.eq_ignore_ascii_case("box.ts.net"), "{text}");
    }
    if push::Subscription::new(text, "", "") == Err(push::PushError::Key) {
        // The address was taken: one of the services, with nothing before it.
        let host = text.trim_start_matches("https://").split('/').next();
        let host = host.unwrap_or_default();
        assert!(!host.contains(['@', ':', '\\', '?', '#']), "{text}");
    }
});
