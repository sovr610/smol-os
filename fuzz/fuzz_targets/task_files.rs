// SPDX-License-Identifier: GPL-3.0-or-later
//! The files a project's tasks are read from (D-134), and the output of a
//! run (its plain text is the same however it is cut). Nothing panics, and
//! every name can go into a shell as it is.
#![no_main]

use libfuzzer_sys::fuzz_target;
use termos_core::runs::Plain;
use termos_devkit::tasks;

fuzz_target!(|data: &[u8]| {
    let text = String::from_utf8_lossy(data);
    let names = tasks::make_targets(&text, |_| false)
        .into_iter()
        .chain(tasks::just_recipes(&text))
        .chain(tasks::mise_tasks(&text).unwrap_or_default());
    for n in names {
        assert!(!n.starts_with('-'));
        assert!(
            n.chars()
                .all(|c| c.is_ascii_alphanumeric() || "_-.:/".contains(c))
        );
    }
    let _ = tasks::jsonc(&text);

    let lines = |parts: &mut dyn Iterator<Item = &[u8]>| {
        let mut out = Vec::new();
        let mut p = Plain::default();
        for part in parts {
            p.feed(part, &mut |l| out.push(l.to_owned()));
        }
        p.finish(&mut |l| out.push(l.to_owned()));
        out
    };
    let size = data.first().map_or(1, |b| usize::from(*b) % 7 + 1);
    assert_eq!(
        lines(&mut std::iter::once(data)),
        lines(&mut data.chunks(size))
    );
});
