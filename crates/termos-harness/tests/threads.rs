// SPDX-License-Identifier: GPL-3.0-or-later
//! No thread of a helper stays when it is over. Alone in its program: all threads
//! are counted.
#![cfg(target_os = "linux")]

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use common::fixture;
use termos_core::agents::{Agents, Answer};
use termos_harness::helper::Wanted;
use termos_harness::queue::Plans;
use termos_harness::runner::Context;

fn until(what: &str, ok: impl Fn() -> bool) {
    let start = Instant::now();
    while !ok() {
        assert!(start.elapsed() < common::T, "{what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn harnesses() -> usize {
    let all = std::fs::read_dir("/proc/self/task")
        .expect("threads")
        .flatten();
    let name = |t: &std::fs::DirEntry| std::fs::read_to_string(t.path().join("comm"));
    let ours = |t: &std::fs::DirEntry| name(t).is_ok_and(|c| c.starts_with("termos-harness"));
    all.filter(ours).count()
}

#[test]
fn no_thread_stays() {
    let f = fixture("echo done\n", &[], "");
    let plans = Plans::new(&f.ctx.state_dir);
    let list = Agents::default();
    let ctx = Context {
        list: Some(list.clone()),
        ..f.ctx.clone()
    };
    plans.can_run(Arc::new(move |_| Ok(ctx.clone())));
    for answer in [Answer::Allow, Answer::Deny] {
        let wanted = Wanted {
            who: "claude in 1:api".into(),
            cli: Some("claude".into()),
            pane: 7,
            boxed: false,
            to: None,
            kind: "review".into(),
            title: "Look".into(),
            prompt: "Look.".into(),
            folder: f.project.clone(),
            within: None,
        };
        let id = plans.ask_helper(&wanted).expect("asked");
        let open = || {
            let rows = list.rows();
            rows.iter().find_map(|r| r.question.clone())
        };
        until("a question", || open().is_some());
        list.answer(open().expect("one").id(), answer)
            .expect("open");
        plans.wait_for_helper(7, &id, common::T).expect("known");
        until("a thread stays", || harnesses() == 0);
    }
}
