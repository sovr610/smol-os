// SPDX-License-Identifier: GPL-3.0-or-later
//! What GitHub and GitLab answer through `gh` and `glab` (D-157): the head and
//! body of a reply, a pull request with its checks and comments, a job's log,
//! and addresses. All of it is somebody else's. Nothing panics, what comes out
//! of it is clean, and what an agent is given has no mark of a chat template
//! and names no file to a CLI.
#![no_main]

use libfuzzer_sys::fuzz_target;
use termos_core::for_models;
use termos_devkit::follow_words;
use termos_devkit::forge::look::Look;
use termos_devkit::forge::{Kind, Pull, github, gitlab, logs, place_of, tool};

fn check(pull: &Pull, look: &Look) {
    for c in look.checks() {
        for text in [&c.name, &c.workflow] {
            assert!(!text.contains(char::is_control));
        }
        assert!(c.link.is_empty() || c.link.starts_with("http"));
        // It becomes a part of a request.
        assert!(c.job.as_ref().is_none_or(|j| !j.contains(['?', '#', ' ', '\n'])));
    }
    for here in [true, false] {
        let items = follow_words::items(look, here);
        let all: Vec<_> = items.iter().collect();
        let m = follow_words::for_agent(pull, look, here, &all);
        assert_eq!(m.sent.len() + m.left, all.len());
        assert!(m.text.len() < 64 * 1024);
        assert_eq!(for_models::without_marks(&m.text), m.text);
        // Nothing that a CLI would read a file for.
        assert!(!["@/", "@~", "@."].iter().any(|at| m.text.contains(at)));
        let rows = follow_words::rows(look, &items, std::path::Path::new("runs"), &|_| String::new());
        assert!(rows.iter().all(|r| !r.text().contains('\n')));
    }
}

fuzz_target!(|data: &[u8]| {
    let text = String::from_utf8_lossy(data);
    let hub = Pull::parse("https://github.com/o/r/pull/12", Kind::GitHub);
    let lab = Pull::parse("https://gitlab.com/g/r/-/merge_requests/3", Kind::GitLab);
    let (Some(hub), Some(lab)) = (hub, lab) else {
        unreachable!("both are fine");
    };
    if let Some(look) = github::look_in(data, &hub) {
        check(&hub, &look);
    }
    if let Some(look) = gitlab::look_in(data, &lab) {
        check(&lab, &look);
    }
    if let Err(e) = tool::answer_in(data, &text, 0) {
        assert!(!e.says(Kind::GitHub, "github.com").contains('\n'));
    }
    let _ = github::job_of(&text, &hub.place);

    let lines: Vec<&str> = text.lines().collect();
    for kind in [Kind::GitHub, Kind::GitLab] {
        let step = logs::failure(kind, &lines);
        assert!(step.len() <= lines.len() + 1);
        if let Some(p) = Pull::parse(&text, kind) {
            assert_eq!(Pull::parse(&p.url(), kind), Some(p));
        }
    }
    if let Some(p) = place_of(&text, &|_| None, &|_| Some(Kind::GitLab)) {
        assert!(!p.repo.contains("..") || p.repo.split('/').all(|s| s != ".."));
        assert!(!p.web().contains(char::is_whitespace));
    }
});
