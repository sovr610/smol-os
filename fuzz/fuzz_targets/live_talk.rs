// SPDX-License-Identifier: GPL-3.0-or-later
//! What Claude Code and Codex print while they are talked with (D-176). Whatever
//! it is: no panic, every line of ours is one line of JSON, and nothing is
//! allowed that the user has not allowed.
#![no_main]

use libfuzzer_sys::fuzz_target;
use serde_json::Value;
use termos_harness::live::{Talk, claude, codex};

fn check(sent: &str) -> Option<Value> {
    assert!(sent.ends_with('\n') && sent.matches('\n').count() == 1);
    let v: Value = serde_json::from_str(sent).expect("our own JSON");
    assert!(v["params"].get("cwd").is_none());
    (v["result"]["decision"] == "accept").then(|| v["id"].clone())
}

fuzz_target!(|data: (u8, String)| {
    let (how, text) = data;
    let wanted = codex::Wanted {
        prompt: "p".into(),
        writes: how & 1 != 0,
        asks: how & 2 != 0,
        resume: (how & 4 != 0).then(|| "r".into()),
        ..codex::Wanted::default()
    };
    for mut talk in [
        Talk::codex(wanted),
        Talk::Claude(claude::Talk::new("p".into())),
    ] {
        check(&talk.begin());
        let mut open: Vec<String> = Vec::new();
        for (n, line) in text.lines().enumerate() {
            let step = talk.line(line);
            for l in &step.send {
                assert_eq!(check(l), None, "allowed by nobody");
            }
            open.retain(|k| !step.gone.contains(k));
            open.extend(step.wishes.into_iter().filter(|w| w.shown.is_some()).map(|w| w.key));
            let mut out = Vec::new();
            match n % 5 {
                1 => out = talk.say(n as u64, line),
                2 if how & 8 != 0 => out = talk.interrupt(),
                _ => {}
            }
            for l in &out {
                assert_eq!(check(l), None);
            }
            if n % 3 == 2
                && let Some(key) = open.pop()
            {
                let yes = n % 2 == 0;
                let said = talk.answer(&key, yes);
                assert!(said.len() <= 1);
                for l in &said {
                    assert_eq!(check(l).is_some(), yes);
                }
                assert!(talk.answer(&key, true).is_empty(), "answered once");
            }
        }
    }
});
