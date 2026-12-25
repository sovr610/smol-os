// SPDX-License-Identifier: GPL-3.0-or-later
//! What a repository's files say (D-131): the front matter of a skill, and
//! a diff and a `.env` file searched for credentials. Read without
//! panicking, and a finding never shows the value.
#![no_main]

use libfuzzer_sys::fuzz_target;
use termos_devkit::{leaks, trust};

fuzz_target!(|data: &[u8]| {
    let text = String::from_utf8_lossy(data);
    let _ = trust::matter_asks(&text, data.len() % 2 == 0);
    let (diff, env) = text.split_once('\u{1}').unwrap_or((&text, ""));
    let _ = leaks::in_text(diff, env);
    // Added on its own, a value from the file is found, by name only.
    let value = "q8w7e6r5t4y3u2";
    let diff = "+++ b/a\n@@ -0,0 +1 @@\n+q8w7e6r5t4y3u2\n";
    let found = leaks::in_text(diff, &format!("{env}\nAPI_KEY={value}\n"));
    assert!(!leaks::list(&found).is_empty());
});
