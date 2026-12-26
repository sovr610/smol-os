// SPDX-License-Identifier: GPL-3.0-or-later
//! What somebody wrote for agents (D-154): a skill's front matter, a page of
//! rules, and the marks of chat templates in any text. Read without panicking,
//! and nothing that is given to a model has such a mark or hides a character.
//! What a model writes back leaves a file as it was, but for the change.
#![no_main]

use libfuzzer_sys::fuzz_target;
use termos_core::{for_models, skills};

fuzz_target!(|data: &[u8]| {
    let text = String::from_utf8_lossy(data);
    let clean = |t: &str| {
        assert_eq!(for_models::without_marks(t), t);
        assert_eq!(for_models::without_unseen(t), t);
    };
    let (matter, body) = skills::parse(&text);
    assert!(text.ends_with(body));
    for line in [matter.name, matter.description].into_iter().flatten() {
        assert!(line.chars().count() <= 1024 && !line.contains('\n'));
        clean(&line);
    }
    let page = for_models::page(body);
    assert!(page.len() <= body.len());
    clean(&for_models::without_marks(&page));
    let (result, _) = for_models::result(&text);
    clean(&result);
    assert!(!for_models::result(&result).1, "nothing more to change");
    let file = for_models::Seen::new(&text);
    assert_eq!(file.write(&result), text);
    let other = body.get(..body.len() / 2).unwrap_or_default();
    file.write(other);
    if file.count(other) > 0 {
        assert_eq!(file.replace(other, &for_models::result(other).0), text);
        file.replace(other, &page);
    }
});
