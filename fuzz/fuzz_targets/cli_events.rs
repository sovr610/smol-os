// SPDX-License-Identifier: GPL-3.0-or-later
//! What headless Claude Code and Codex CLI print (D-100), what Claude Code
//! says its version is, and an account's settings as far as they concern its
//! sandbox (M14d); what Google says of a release of Antigravity CLI, and that
//! CLI of its sign-in (D-156): anything is read without panicking.
#![no_main]

use libfuzzer_sys::fuzz_target;
use termos_devkit::antigravity;
use termos_harness::{claude_sandbox, events};

fuzz_target!(|data: &[u8]| {
    let text = String::from_utf8_lossy(data);
    let _ = claude_sandbox::Own::parse(&text);
    let _ = termos_devkit::cli_agents::version_said(&text);
    if let Ok(r) = antigravity::release_from(&text, "linux-x64", "1.0.0") {
        assert!(r.url.starts_with(antigravity::RELEASES) && r.sum.hex().len() == 128);
    }
    for ended in [0, 1] {
        let said = antigravity::status(&text, Some(ended)).line();
        assert!(!said.contains(char::is_control));
    }
    for line in text.lines() {
        let _ = events::claude_line(line);
        let _ = events::claude_began(line);
        let _ = events::codex_line(line);
        let _ = events::is_limit(line);
    }
});
