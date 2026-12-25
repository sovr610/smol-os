// SPDX-License-Identifier: GPL-3.0-or-later
//! A model's command lines, as the permission engine reads them (D-060,
//! D-131): any line is read without panicking, and `.git` becomes writable
//! only for a line that is git alone.
#![no_main]

use libfuzzer_sys::fuzz_target;
use termos_ai::policy;

fuzz_target!(|data: &[u8]| {
    let line = String::from_utf8_lossy(data);
    let shape = policy::classify(&line);
    if shape.git_write {
        assert!(!shape.git_chained);
        assert!(shape.inner.iter().all(|c| c.starts_with("git")));
    }
});
