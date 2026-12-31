// SPDX-License-Identifier: GPL-3.0-or-later
//! The files of kept plans (D-180): any text is a plan or an error, never a
//! panic, and a plan that is accepted names nothing outside of its folders.
#![no_main]

use libfuzzer_sys::fuzz_target;
use termos_harness::kept;

fuzz_target!(|data: &[u8]| {
    let text = String::from_utf8_lossy(data);
    let Ok(k) = kept::parse("a", &text) else {
        return;
    };
    assert!(k.plan().check(0).is_ok());
    for name in k.worktree.iter().chain(&k.branch).chain(&k.base) {
        assert!(!name.contains("..") && !name.starts_with(['-', '/']));
    }
    let again = serde_json::to_string(&k).expect("JSON");
    assert_eq!(kept::parse("a", &again).expect("a plan"), k);
});
