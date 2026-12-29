// SPDX-License-Identifier: GPL-3.0-or-later
//! What programs in a sandbox send to its proxy (D-168), and what the user's
//! own proxy answers. Nothing panics, it does not matter in how many pieces
//! the bytes come, and what goes on reads as the one request that was judged.
#![no_main]

use libfuzzer_sys::fuzz_target;
use termos_ai::wall::request::{LONGEST, MOST_LINES, Request, Through, answer, parse};

fuzz_target!(|data: &[u8]| {
    let whole = parse(data);
    let cut = data.len() / 2;
    match parse(&data[..cut]) {
        Ok(None) => {}
        early => assert_eq!(early, whole),
    }
    if let Ok(Some((request, len))) = whole {
        assert!(len <= data.len() && len <= LONGEST);
        assert!(data[..len].ends_with(b"\r\n\r\n"));
        if let Request::Plain(p) = request {
            let next = p.head(Some(Through { sign_in: None }));
            // With the lines of ours it can be more than we take ourselves.
            let lines = next.iter().filter(|b| **b == b'\n').count();
            if next.len() < LONGEST && lines <= MOST_LINES {
                let Ok(Some((Request::Plain(again), all))) = parse(&next) else {
                    panic!("it reads as something else");
                };
                assert_eq!(all, next.len());
                assert_eq!((&again.to, again.body), (&p.to, p.body));
            }
        }
    }
    if let Ok(Some((number, len))) = answer(data) {
        assert!(number < 1000 && len <= data.len());
    }
});
