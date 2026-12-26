// SPDX-License-Identifier: GPL-3.0-or-later
//! What git prints about a checkout (D-139): its status, the list of
//! changed files, their attributes and a diff, with names and contents from
//! a repository someone else wrote. Also which files an agent's message
//! names. Read without panicking, each file once.
#![no_main]

use libfuzzer_sys::fuzz_target;
use termos_devkit::{changes, order};

fuzz_target!(|data: &[u8]| {
    let text = String::from_utf8_lossy(data);
    changes::fuzz(&text);
    let (said, path) = text.split_once('\u{1}').unwrap_or((&text, "src/a.rs"));
    let _ = order::kind(path, data.len() % 2 == 0);
    let _ = order::mentions(said, path);
    // Named on its own, a file is named.
    if !path.is_empty() && !path.contains(char::is_whitespace) {
        assert!(order::mentions(&format!("changed `{path}` now"), path));
    }
});
