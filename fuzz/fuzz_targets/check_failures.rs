// SPDX-License-Identifier: GPL-3.0-or-later
//! What a project's checks print (D-140): the names of the failed tests,
//! whether there were any, and what makes two failures the same; and the
//! kernel's list of sockets. The programs, and the names of tests and files,
//! are someone else's. Nothing panics, and nothing that failed is taken for
//! a pass.
#![no_main]

use libfuzzer_sys::fuzz_target;
use termos_devkit::checks::{self, Done, Outcome, Step, Verdict};
use termos_devkit::run::End;

fuzz_target!(|data: &[u8]| {
    let text = String::from_utf8_lossy(data);
    let step = Step {
        name: "test".into(),
        command: "make test".into(),
        dir: std::path::PathBuf::new(),
        from: "Makefile".into(),
    };
    let (failing, named) = checks::failing(&step.command, &text);
    assert!(failing.len() <= 300);
    assert!(!named || !failing.is_empty());
    assert!(
        failing
            .iter()
            .all(|n| !n.trim().is_empty() && !n.contains('\n'))
    );
    let outcome = |code| checks::outcome(&step, End::Exited(Some(code)), &text);
    for code in [1, 2, 127] {
        assert_ne!(outcome(code), Outcome::Passed);
    }
    assert_ne!(outcome(0), Outcome::Failed);
    let print = checks::print(&text);
    assert_eq!(print, checks::print(&text));

    let done = Done {
        outcome: Outcome::Failed,
        exit: Some(1),
        failing,
        named,
        tail: text.lines().map(str::to_owned).collect(),
        print,
        ..Done::not_run(&step, "")
    };
    let passed = Done {
        outcome: Outcome::Passed,
        ..done.clone()
    };
    // After a pass it is always the change's.
    assert!(matches!(
        checks::judge(Some(&passed), &done),
        Verdict::Failed { .. }
    ));
    assert_ne!(checks::judge(None, &done), Verdict::FailedBefore);
    // The same twice is nothing new.
    assert!(!matches!(
        checks::judge(Some(&done), &done),
        Verdict::Failed { .. } | Verdict::Passed
    ));

    for p in termos_ai::sandbox::parse_listening(&text) {
        assert!(p.has_root() && !p.to_string_lossy().contains('\n'));
    }
});
