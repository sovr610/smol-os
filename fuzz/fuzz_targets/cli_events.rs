// SPDX-License-Identifier: GPL-3.0-or-later
//! What headless Claude Code and Codex CLI print (D-100), what Claude Code
//! says its version is, and an account's settings as far as they concern its
//! sandbox (M14d): anything is read without panicking.
#![no_main]

use libfuzzer_sys::fuzz_target;
use termos_harness::{claude_sandbox, events};

fuzz_target!(|data: &[u8]| {
    let text = String::from_utf8_lossy(data);
    let _ = claude_sandbox::Own::parse(&text);
    let _ = termos_devkit::cli_agents::version_said(&text);
    for line in text.lines() {
        let _ = events::claude_line(line);
        let _ = events::codex_line(line);
        let _ = events::is_limit(line);
    }
});
