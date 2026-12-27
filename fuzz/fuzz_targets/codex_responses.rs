// SPDX-License-Identifier: GPL-3.0-or-later
//! What Codex CLI asks a model on this computer, and the events that come
//! back: whatever is in them, llama-server gets nothing it would refuse by its
//! kind, and Codex one end.
#![no_main]

use std::collections::BTreeSet;

use libfuzzer_sys::fuzz_target;
use serde_json::Value;
use termos_models::responses::{Events, request};

fn list<'a>(v: &'a Value, key: &str) -> impl Iterator<Item = &'a Value> {
    v[key].as_array().into_iter().flatten()
}

fuzz_target!(|data: &[u8]| {
    // The question, and what the model's server says to it.
    let mut parts = data.splitn(2, |b| *b == 0);
    let (question, said) = (parts.next().unwrap_or(&[]), parts.next().unwrap_or(&[]));
    let asked = serde_json::from_slice::<Value>(question).map(request);
    let names = match asked {
        Ok(Ok(asked)) => {
            let mut names = BTreeSet::new();
            for tool in list(&asked.body, "tools") {
                assert_eq!(tool["type"], "function");
                let name = tool["name"].as_str().unwrap_or_default();
                assert!(name.is_empty() || names.insert(name), "{name:?} twice");
            }
            for item in list(&asked.body, "input") {
                let role = item["role"].as_str().unwrap_or_default();
                assert!(!matches!(role, "system" | "developer"), "{item}");
                if item["type"] == "function_call" {
                    let arguments = item["arguments"].as_str().expect("a text");
                    let v: Value = serde_json::from_str(arguments).expect("JSON");
                    assert!(v.is_object() && item.get("namespace").is_none(), "{item}");
                }
                if item["type"] == "function_call_output" {
                    assert!(item["call_id"].is_string(), "{item}");
                }
            }
            // What it can read is not changed any more.
            let again = request(asked.body.clone()).expect("the same");
            assert_eq!(again.body, asked.body);
            asked.names
        }
        _ => Default::default(),
    };
    let read = |pieces: &[&[u8]]| {
        let mut events = Events::new(names.clone(), Some(1000));
        let mut out = String::new();
        for p in pieces {
            for e in events.feed(p) {
                assert!(e.ends_with("\n\n"), "{e:?}");
                let mut lines = e.lines().filter(|l| !l.is_empty());
                let whole = |l: &str| l.starts_with("event: ") || l.starts_with("data: ");
                assert!(lines.all(whole) && !e.contains('\r'), "{e:?}");
                out.push_str(&e);
            }
        }
        out.push_str(&events.end().unwrap_or_default());
        assert!(events.ended() && events.feed(said).is_empty() && events.end().is_none());
        out
    };
    let whole = read(&[said]);
    let (a, b) = said.split_at(said.len() / 2);
    // An id of our own is another one each time, and always as long.
    assert_eq!(read(&[a, b]).len(), whole.len());
});
