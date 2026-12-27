// SPDX-License-Identifier: GPL-3.0-or-later
//! What comes back from a sign-in to an MCP server, and what such a server
//! asks the user (D-161): the address at which the browser ended, what the
//! service says about itself, its answer to a request for tokens, and a form.
//! All of it is somebody else's. Nothing panics, no address in the clear is
//! taken, and an answer always fits its form.
#![no_main]

use libfuzzer_sys::fuzz_target;
use termos_ai::mcp::callback;
use termos_ai::mcp::{oauth, questions};

fuzz_target!(|data: &[u8]| {
    let text = String::from_utf8_lossy(data);
    if let Ok(answer) = callback::parse(&text) {
        // The same as the target of a request, and it says nothing of itself.
        let shown = format!("{answer:?}");
        assert!(shown.starts_with("Callback(a "));
    }
    let (first, rest) = text.split_once('\n').unwrap_or((&text, ""));
    let _ = callback::parse(&format!("/callback?{first}"));
    oauth::fuzz(first, rest);
    questions::fuzz(first, rest);
});
