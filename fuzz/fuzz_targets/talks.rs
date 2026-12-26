// SPDX-License-Identifier: GPL-3.0-or-later
//! The agent CLIs' logs, read for the list of conversations: any text is
//! read without panicking, and a title stays one short line. The first
//! byte picks the CLI.
#![no_main]

use libfuzzer_sys::fuzz_target;
use termos_devkit::talks;

fuzz_target!(|data: &[u8]| {
    let Some((tool, text)) = data.split_first() else {
        return;
    };
    talks::fuzz(*tool, &String::from_utf8_lossy(text));
});
