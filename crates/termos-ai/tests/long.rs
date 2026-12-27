// SPDX-License-Identifier: GPL-3.0-or-later
//! Conversations that are longer than the model's window (D-152), against
//! stand-ins that count what they are sent, refuse what is too long as the
//! real servers do, and check what those check: a result for each call, no
//! empty message, thinking that still fits what was before it.

mod common;

use std::num::NonZeroU32;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use common::long::*;
use common::{Answer, MockServer};
use secrecy::SecretString;
use serde_json::{Value, json};
use termos_ai::agent::{self, Input, Item, Launch, Phase, ToolState};
use termos_ai::history::{self, Saved};
use termos_ai::provider::{Block, Message, Role};
use termos_core::config::agents::ProviderKind;

/// Forty files are read, which is several times what the model takes. The
/// window is known, so nothing is ever refused, and it is made shorter a few
/// times only.
#[test]
fn a_long_run_goes_on_past_the_window() {
    for (window, size, per, most_rewrites) in [
        (8192, 3000, 3.8, 14),
        (32_768, 12_000, 3.8, 12),
        // As dense as a lock file: more tokens than TermOS thinks at first.
        (32_768, 12_000, 2.5, 20),
        (65_536, 12_000, 3.8, 6),
    ] {
        let dir = tempfile::tempdir().expect("tempdir");
        project(dir.path(), 40, size);
        let mut chat = Chat::new(window, reader(40));
        chat.per = per;
        let (server, seen) = chat.start();
        let launch = launch(dir.path(), &server.base, ProviderKind::OpenaiCompatible);
        let state = launch.paths.state_dir.clone();
        let answer = ask(launch, "Read them all").expect("answered");
        assert_eq!(answer.text, "All read.");
        let bodies = asked(&server);
        assert_eq!(bodies.len(), 41, "{window}: none in vain");
        assert_eq!(seen.refused(), 0, "{window}");
        let last = bodies.last().expect("one").to_string();
        assert!(
            last.contains(&format!("{LEFT_OUT}read_file f0.txt, ")),
            "{last}"
        );
        assert!(last.contains("Read it again if you need it.]"));
        // What the model has just read is there.
        assert!(last.contains("file 39 line 1:"));
        let n = rewrites(&bodies);
        assert!((1..=most_rewrites).contains(&n), "{window}: {n} times");
        // A good part of the window is used.
        assert!(seen.longest.load(Ordering::SeqCst) > window / 2);
        assert_eq!(
            answer
                .notes
                .iter()
                .filter(|n| n.starts_with("To save room"))
                .count(),
            1,
            "{:?}",
            answer.notes
        );
        // All of it stays on disk.
        let saved = Saved::load(&history::dir(&state), &answer.session).expect("saved");
        assert_eq!(saved.messages.len(), 82);
        let text = serde_json::to_string(&saved.messages).expect("json");
        for n in 0..40 {
            assert!(text.contains(&format!("file {n} line 40:")), "file {n}");
        }
        assert!(!text.contains(LEFT_OUT));
        assert!(!saved.shortened.is_empty());
        assert!(saved.length.is_some_and(|l| l.messages == 82));
    }
}

/// Nobody says how much the model takes, until it refuses: with a 400, in the
/// middle of a stream, with or without a number.
#[test]
fn a_refusal_for_length_is_recovered_from() {
    for (kind, refuses, thinks) in [
        (ProviderKind::OpenaiCompatible, Refuses::InFull, 0),
        (ProviderKind::OpenaiCompatible, Refuses::InTheStream, 0),
        (ProviderKind::OpenaiCompatible, Refuses::InWords, 0),
        (ProviderKind::Openai, Refuses::InFull, 0),
        (ProviderKind::Kimi, Refuses::InFull, 300),
        (ProviderKind::Local, Refuses::InFull, 300),
    ] {
        let dir = tempfile::tempdir().expect("tempdir");
        project(dir.path(), 20, 6000);
        let mut chat = Chat::new(16_384, reader(20));
        chat.listed = false;
        chat.refuses = refuses;
        chat.thinks = thinks;
        let (server, seen) = chat.start();
        let answer =
            ask(launch(dir.path(), &server.base, kind), "Read them all").expect("answered");
        assert_eq!(answer.text, "All read.", "{kind}");
        // Once it is known, or that it is less than that, it is not run into
        // again.
        assert_eq!(seen.refused(), 1, "{kind}");
        assert!(
            answer.notes.contains(
                &"The conversation was too long for the model. Old results of tools were left out."
                    .to_owned()
            ),
            "{:?}",
            answer.notes
        );
        assert!(answer.refused.is_empty());
    }
}

/// One read of a file of 12 KB, which used to end a conversation with a small
/// model. The rest of the file is read with `offset`.
#[test]
fn a_file_gets_no_more_than_its_share() {
    for (window, all) in [(4096, false), (32_768, true), (65_536, true)] {
        let dir = tempfile::tempdir().expect("tempdir");
        project(dir.path(), 1, 12_000);
        let (server, seen) = Chat::new(window, |seen| match seen {
            0 => Step::Call(vec![read("f0.txt".into())]),
            _ => Step::Say("All read."),
        })
        .start();
        let answer = ask(
            launch(dir.path(), &server.base, ProviderKind::OpenaiCompatible),
            "Read it",
        );
        assert_eq!(answer.expect("answered").text, "All read.");
        assert_eq!(seen.refused(), 0, "{window}");
        let bodies = asked(&server);
        let result = messages(&bodies[1])[3]["content"]
            .as_str()
            .expect("a result");
        assert!(result.starts_with("1\tfile 0 line 1: let"));
        if all {
            assert!(
                result.contains("line 240:") && !result.contains("go on"),
                "{window}"
            );
            continue;
        }
        assert!(result.len() <= window * 3 / 4, "{}", result.len());
        let note = result.lines().last().expect("a note");
        let shown = result.lines().count() - 1;
        let total = std::fs::read_to_string(dir.path().join("project/f0.txt")).expect("read");
        assert_eq!(
            note,
            format!(
                "[lines 1-{shown} of {}; go on with offset {}]",
                total.lines().count(),
                shown + 1
            )
        );
    }
}

/// Many calls in one answer share the room. A window that is known only after
/// the refusal cuts them, too, although the model has not read them yet.
#[test]
fn calls_of_one_round_share_the_room() {
    for listed in [true, false] {
        let dir = tempfile::tempdir().expect("tempdir");
        project(dir.path(), 8, 12_000);
        let mut chat = Chat::new(16_384, |seen| match seen {
            0 => Step::Call((0..8).map(|n| read(format!("f{n}.txt"))).collect()),
            _ => Step::Say("All read."),
        });
        chat.listed = listed;
        let (server, seen) = chat.start();
        let launch = launch(dir.path(), &server.base, ProviderKind::OpenaiCompatible);
        let answer = ask(launch, "Read them").expect("answered");
        assert_eq!(answer.text, "All read.");
        assert_eq!(seen.refused(), usize::from(!listed));
        let bodies = asked(&server);
        let results: Vec<&str> = messages(bodies.last().expect("one"))
            .iter()
            .filter(|m| m["role"] == "tool")
            .filter_map(|m| m["content"].as_str())
            .collect();
        let all: usize = results.iter().map(|r| r.len()).sum();
        assert!(all <= 16_384 * 3 / 2, "half of the window: {all}");
        for (n, r) in results.iter().enumerate() {
            assert!(
                r.contains(&format!("file {n} line 1:")),
                "each has its part"
            );
            assert!(r.contains("go on with offset "), "{r}");
        }
        let cut =
            "The conversation was too long for the model. The last results of tools were cut.";
        assert_eq!(answer.notes.iter().any(|n| n == cut), !listed);
    }
}

/// Text can have twice as many tokens as TermOS thinks: base64, numbers, some
/// languages. All the calls of a round are then too much together, and what the
/// model has not read yet has to be cut again, or the conversation ends there.
#[test]
fn dense_text_does_not_end_a_conversation() {
    for (window, per, calls, listed, refuses, most_refused) in [
        (8192, 1.8, 8, true, Refuses::InFull, 1),
        (16_384, 1.3, 3, true, Refuses::InFull, 1),
        (4096, 2.5, 3, true, Refuses::InFull, 2),
        // It has to find out by itself how much the model takes.
        (8192, 1.8, 3, false, Refuses::InWords, 5),
        (4096, 3.8, 8, false, Refuses::InWords, 5),
    ] {
        let dir = tempfile::tempdir().expect("tempdir");
        project(dir.path(), 12, 40_000);
        let mut chat = Chat::new(window, move |seen| {
            if seen < 12 {
                let round = seen..(seen + calls).min(12);
                Step::Call(round.map(|n| read(format!("f{n}.txt"))).collect())
            } else {
                Step::Say("All read.")
            }
        });
        (chat.per, chat.listed, chat.refuses) = (per, listed, refuses);
        let (server, seen) = chat.start();
        let launch = launch(dir.path(), &server.base, ProviderKind::OpenaiCompatible);
        let answer = ask(launch, "Read them all");
        assert_eq!(
            answer.map(|a| a.text),
            Ok("All read.".into()),
            "{window} {per} {calls}"
        );
        let refused = seen.refused();
        assert!(
            refused <= most_refused,
            "{window} {per} {calls}: {refused} times"
        );
    }
}

/// A server that names no number refuses once or twice, not in each round.
#[test]
fn a_window_without_a_number_is_found_out() {
    let dir = tempfile::tempdir().expect("tempdir");
    project(dir.path(), 24, 40_000);
    let mut chat = Chat::new(16_384, reader(24));
    (chat.listed, chat.refuses) = (false, Refuses::InWords);
    let (server, seen) = chat.start();
    let launch = launch(dir.path(), &server.base, ProviderKind::OpenaiCompatible);
    let state = launch.paths.state_dir.clone();
    let answer = ask(launch, "Read them all").expect("answered");
    assert_eq!(answer.text, "All read.");
    assert!(seen.refused() <= 3, "{} times", seen.refused());
    // Nobody has said it, so it is not said to be known.
    let saved = Saved::load(&history::dir(&state), &answer.session).expect("saved");
    assert_eq!(saved.window, None);
}

/// A refusal that was none: what is taken afterwards counts.
#[test]
fn a_guess_that_is_wrong_is_forgotten() {
    let dir = tempfile::tempdir().expect("tempdir");
    project(dir.path(), 2, 40_000);
    let mut chat = Chat::new(100_000, reader(2));
    chat.listed = false;
    let first = AtomicUsize::new(0);
    let server = MockServer::start_on_thread(move |req| {
        if req.method == "POST" && first.fetch_add(1, Ordering::SeqCst) == 0 {
            return error(400, "prompt is too long");
        }
        chat.answer(req, &Seen::default())
    });
    let launch = launch(dir.path(), &server.base, ProviderKind::OpenaiCompatible);
    let handle = agent::start(launch).expect("start");
    wait_until(&handle, "ready", |v| v.phase == Phase::Ready);
    say(&handle, "ready?");
    say(&handle, "Read them all");
    let last = asked(&server).pop().expect("one");
    let result = messages(&last).last().expect("one")["content"]
        .as_str()
        .expect("text");
    assert!(result.len() > 40_000, "{}", result.len());
    handle.send(Input::Close);
}

/// `max-tokens` is more than the model has: some servers count it as used.
#[test]
fn too_much_room_for_the_answer_is_made_less() {
    let dir = tempfile::tempdir().expect("tempdir");
    project(dir.path(), 12, 3000);
    let mut chat = Chat::new(16_384, reader(12));
    chat.refuses = Refuses::WithTheReply;
    let (server, seen) = chat.start();
    let mut launch = launch(dir.path(), &server.base, ProviderKind::OpenaiCompatible);
    let lab = launch.agents.providers.get_mut("lab").expect("lab");
    lab.max_tokens = Some(16_000);
    lab.context = NonZeroU32::new(16_384);
    let answer = ask(launch, "Read them all").expect("answered");
    assert_eq!(answer.text, "All read.");
    assert_eq!(seen.refused(), 1, "{:?}", answer.notes);
    let bodies = asked(&server);
    assert_eq!(bodies[0]["max_tokens"], 16_000);
    assert!(
        bodies[1]["max_tokens"]
            .as_u64()
            .is_some_and(|n| (1000..14_000).contains(&n))
    );

    // In the middle of a conversation, too: nothing is left out for it.
    let mut chat = Chat::new(16_384, reader(9));
    chat.refuses = Refuses::WithTheReply;
    let (server, seen) = chat.start();
    let mut launch = self::launch(dir.path(), &server.base, ProviderKind::OpenaiCompatible);
    let lab = launch.agents.providers.get_mut("lab").expect("lab");
    (lab.max_tokens, lab.context) = (Some(9000), NonZeroU32::new(16_384));
    let answer = ask(launch, "Read them all").expect("answered");
    assert_eq!((answer.text.as_str(), seen.refused()), ("All read.", 1));
    let bodies = asked(&server);
    let short = bodies.iter().position(|b| b["max_tokens"] != 9000);
    assert!(short.is_some_and(|n| n > 4), "{short:?}");
    assert!(!bodies.last().expect("one").to_string().contains(LEFT_OUT));
}

/// What the user said takes most of the window, and cannot be left out: then
/// there is less for a file, not none.
#[test]
fn a_long_message_leaves_less_for_the_files() {
    // In bytes of the message.
    for (window, long) in [(8192, 22_000), (4096, 10_800)] {
        let dir = tempfile::tempdir().expect("tempdir");
        project(dir.path(), 2, 40_000);
        let (server, seen) = Chat::new(window, reader(2)).start();
        let launch = launch(dir.path(), &server.base, ProviderKind::OpenaiCompatible);
        let answer = ask(launch, &"no end to this ".repeat(long / 15));
        assert_eq!(answer.map(|a| a.text), Ok("All read.".into()), "{window}");
        assert!(seen.refused() <= 3, "{window}: {}", seen.refused());
    }
}

/// Anthropic leaves out old results by itself, and TermOS sends everything as
/// it was, so that no thinking gets lost.
#[test]
fn anthropic_clears_by_itself() {
    let dir = tempfile::tempdir().expect("tempdir");
    project(dir.path(), 40, 3000);
    let (server, seen) = Anthropic::new(16_384, reader(40)).start();
    let launch = launch(dir.path(), &server.base, ProviderKind::Anthropic);
    let state = launch.paths.state_dir.clone();
    let answer = ask(launch, "Read them all").expect("answered");
    assert_eq!(answer.text, "All read.");
    assert_eq!(seen.refused(), 0);
    let bodies = asked(&server);
    assert_eq!(bodies.len(), 41);
    let same = |b: &Value| {
        let mut b = b.clone();
        b.as_object_mut().expect("object").remove("cache_control");
        b
    };
    assert_eq!(rewrites(&bodies.iter().map(same).collect::<Vec<_>>()), 0);
    assert!(!bodies.last().expect("one").to_string().contains(LEFT_OUT));
    assert_eq!(
        bodies.last().expect("one")["context_management"],
        json!({"edits": [{
            "type": "clear_tool_uses_20250919",
            "trigger": {"type": "input_tokens", "value": 9830},
            "keep": {"type": "tool_uses", "value": 3},
            "clear_at_least": {"type": "input_tokens", "value": 3276},
        }]})
    );
    assert!(seen.cleared.load(Ordering::SeqCst) > 30);
    let told: Vec<&String> = answer
        .notes
        .iter()
        .filter(|n| n.contains("leaves out"))
        .collect();
    assert_eq!(told.len(), 1, "{:?}", answer.notes);
    assert!(
        told[0].starts_with(
            "The conversation is long: lab leaves out its oldest results of tools (now "
        )
    );
    let saved = Saved::load(&history::dir(&state), &answer.session).expect("saved");
    assert!(saved.shortened.is_empty() && saved.thinking_from == 0);

    // At another address than Anthropic's own the server has to show that it
    // does this. Then TermOS does nothing, also when a round is as large as it
    // can be, and what it adds would not fit without that.
    let dir = tempfile::tempdir().expect("tempdir");
    project(dir.path(), 20, 11_000);
    let (server, seen) = Anthropic::new(16_384, reader(20)).start();
    let launch = self::launch(dir.path(), &server.base, ProviderKind::Anthropic);
    let answer = ask(launch, "Read them all").expect("answered");
    assert_eq!((answer.text.as_str(), seen.refused()), ("All read.", 0));
    assert!(seen.cleared.load(Ordering::SeqCst) > 10);
    assert!(
        !asked(&server)
            .pop()
            .expect("one")
            .to_string()
            .contains(LEFT_OUT)
    );
}

/// A server that speaks Anthropic's API, but not all of it: what it does not
/// know is not sent again, and TermOS leaves out old results by itself. The
/// thinking that no longer fits goes too: dropped by the server where it can,
/// else left out.
#[test]
fn a_server_that_cannot_clear_goes_on() {
    for (listed, binds) in [(true, true), (true, false), (false, true), (false, false)] {
        let dir = tempfile::tempdir().expect("tempdir");
        project(dir.path(), 30, 3000);
        let mut api = Anthropic::new(16_384, reader(30));
        (api.clears, api.binds, api.listed) = (false, binds, listed);
        let (server, seen) = api.start();
        let mut launch = launch(dir.path(), &server.base, ProviderKind::Anthropic);
        let state = launch.paths.state_dir.clone();
        let answer = ask(launch.clone(), "Read them all").expect("answered");
        assert_eq!(answer.text, "All read.", "{listed} {binds}");
        // Where the window was not known, once more to see whether it clears.
        assert_eq!(seen.refused(), if listed { 0 } else { 2 });
        let bodies = asked(&server);
        let with = |field: &str| bodies.iter().filter(|b| !b[field].is_null()).count();
        assert_eq!(with("context_management"), 1, "tried once");
        assert!(bodies.last().expect("one").to_string().contains(LEFT_OUT));
        if binds {
            assert!(with("thinking") > 0);
            assert!(seen.dropped.load(Ordering::SeqCst) > 0);
        }
        // With the next message all thinking of before is left out for good,
        // and the server has nothing to drop.
        let saved = Saved::load(&history::dir(&state), &answer.session).expect("saved");
        assert!(saved.thinking_from > 0);
        launch.resume = Some(answer.session);
        let before = asked(&server).len();
        assert_eq!(ask(launch, "And now?").expect("answered").text, "All read.");
        let after = asked(&server);
        // Once more it is found out that the server cannot clear.
        let body = after.last().expect("one");
        assert!(
            (1..=2).contains(&(after.len() - before)),
            "{listed} {binds}"
        );
        assert!(body["thinking"].is_null());
        let thinking = |m: &Value| {
            let blocks = m["content"].as_array().into_iter().flatten();
            blocks.filter(|b| b["type"] == "thinking").count()
        };
        let old = &messages(body)[..saved.thinking_from];
        assert_eq!(old.iter().map(thinking).sum::<usize>(), 0);
    }
}

/// A refusal that has nothing to do with it does not tell that a server cannot
/// clear.
#[test]
fn another_refusal_does_not_end_the_clearing() {
    let dir = tempfile::tempdir().expect("tempdir");
    project(dir.path(), 1, 100);
    let api = Anthropic::new(16_384, |_| Step::Say("Yes."));
    let refused = AtomicUsize::new(0);
    let server = MockServer::start_on_thread(move |req| {
        // The first message fails, with the field and without it.
        if req.method == "POST" && refused.fetch_add(1, Ordering::SeqCst) < 2 {
            return error(400, "this model is being moved");
        }
        api.answer(req, &Seen::default())
    });
    let handle = agent::start(launch(dir.path(), &server.base, ProviderKind::Anthropic));
    let handle = handle.expect("start");
    wait_until(&handle, "the window", |v| v.window == Some(16_384));
    say(&handle, "ready?");
    assert!(notices(&handle)[0].contains("being moved"));
    say(&handle, "and now?");
    let last = asked(&server).pop().expect("one");
    assert!(!last["context_management"].is_null(), "{last}");
    handle.send(Input::Close);
}

/// The list does not say how much the model takes, so Anthropic cannot be
/// told when to begin. After the refusal it can, and no thinking is lost.
#[test]
fn anthropic_is_told_the_window_when_it_is_known() {
    let dir = tempfile::tempdir().expect("tempdir");
    project(dir.path(), 30, 3000);
    let mut api = Anthropic::new(16_384, reader(30));
    api.listed = false;
    let (server, seen) = api.start();
    let answer = ask(
        launch(dir.path(), &server.base, ProviderKind::Anthropic),
        "Read them all",
    )
    .expect("answered");
    assert_eq!(answer.text, "All read.");
    assert_eq!(seen.refused(), 1);
    assert!(seen.cleared.load(Ordering::SeqCst) > 0);
    let last = asked(&server).pop().expect("one");
    assert!(!last.to_string().contains(LEFT_OUT) && last["thinking"].is_null());
}

/// What a conversation was sent with is sent again when it is opened again:
/// the same places left out, with the same words.
#[test]
fn a_shortened_conversation_is_the_same_when_it_is_opened_again() {
    let dir = tempfile::tempdir().expect("tempdir");
    project(dir.path(), 20, 6000);
    let (server, _) = Chat::new(16_384, reader(20)).start();
    let mut launch = launch(dir.path(), &server.base, ProviderKind::OpenaiCompatible);
    // The same tools and words as in the window, for which it is opened.
    let handle = agent::start(launch.clone()).expect("start");
    wait_until(&handle, "the window", |v| v.window == Some(16_384));
    say(&handle, "Read them all");
    let state = launch.paths.state_dir.clone();
    let before = close(&handle, &state);
    let last = asked(&server).pop().expect("one");
    assert!(before.shortened.len() > 3);

    launch.resume = Some(before.id.clone());
    // Other instructions by now: said at the end, so that nothing changes.
    let profile = termos_core::config::agents::ProfileConfig {
        instructions: Some("Answer in French.".into()),
        ..Default::default()
    };
    launch.agents.profiles.insert("default".into(), profile);
    for n in 0..2 {
        let handle = agent::start(launch.clone()).expect("start");
        wait_until(&handle, "ready", |v| v.phase == Phase::Ready);
        let used = handle.view.lock().expect("view").used;
        assert!(
            used.is_some_and(|u| u > 5000),
            "how full it is shows at once"
        );
        say(&handle, &format!("And now? {n}"));
        close(&handle, &state);
        let again = asked(&server).pop().expect("one");
        assert_eq!(again["tools"], last["tools"]);
        let (was, is) = (messages(&last), messages(&again));
        assert_eq!(is[..was.len()], was[..], "word for word");
        let said = Value::Array(is.clone()).to_string();
        assert_eq!(said.matches("Answer in French.").count(), 1, "said once");
        assert_eq!(said.matches("These replace them:").count(), 1);
    }
    let after = Saved::load(&history::dir(&state), &before.id).expect("saved");
    assert_eq!(after.shortened, before.shortened);
    assert_eq!(after.system, before.system);
}

/// Instructions that were changed and then changed back: the model has read
/// that the other ones count, so it has to hear of it.
#[test]
fn instructions_that_are_taken_back_are_said() {
    let dir = tempfile::tempdir().expect("tempdir");
    project(dir.path(), 1, 100);
    let (server, _) = Chat::new(16_384, |_| Step::Say("Yes.")).start();
    let mut launch = launch(dir.path(), &server.base, ProviderKind::OpenaiCompatible);
    let state = launch.paths.state_dir.clone();
    let mut told = Vec::new();
    for instructions in [None, Some("Answer in French."), None, None] {
        let profile = termos_core::config::agents::ProfileConfig {
            instructions: instructions.map(str::to_owned),
            ..Default::default()
        };
        launch.agents.profiles.insert("default".into(), profile);
        let handle = agent::start(launch.clone()).expect("start");
        wait_until(&handle, "ready", |v| v.phase == Phase::Ready);
        say(&handle, &format!("Well? {}", told.len()));
        launch.resume = Some(close(&handle, &state).id);
        let sent = asked(&server).pop().expect("one");
        let last = messages(&sent).last().expect("one")["content"].to_string();
        told.push((
            last.contains("These replace them:"),
            last.contains("French"),
        ));
    }
    assert_eq!(
        told,
        [(false, false), (true, true), (true, false), (false, false)]
    );
}

/// Another version of TermOS has other tools: what the model thought with the
/// old ones is not sent, or Anthropic would refuse the conversation for good.
#[test]
fn thinking_of_other_tools_is_left_out() {
    let dir = tempfile::tempdir().expect("tempdir");
    project(dir.path(), 3, 1000);
    let (server, _) = Anthropic::new(100_000, reader(3)).start();
    let mut launch = launch(dir.path(), &server.base, ProviderKind::Anthropic);
    let state = launch.paths.state_dir.clone();
    let answer = ask(launch.clone(), "Read them all").expect("answered");
    let folder = history::dir(&state);
    let saved = Saved::load(&folder, &answer.session).expect("saved");
    launch.resume = Some(answer.session.clone());

    // Opened in a window, which has more tools, and where somebody is there.
    let handle = agent::start(launch.clone()).expect("start");
    wait_until(&handle, "ready", |v| v.phase == Phase::Ready);
    say(&handle, "And now?");
    assert_eq!(notices(&handle), ["resumed"]);
    let again = close(&handle, &state);
    let body = asked(&server).pop().expect("one");
    assert!(!body["system"].to_string().contains("no one is there"));
    assert_eq!(again.thinking_from, saved.messages.len());

    // One of a TermOS that did not keep what it was sent with: it is refused
    // once, and goes on.
    let mut old = saved;
    (old.tools_hash, old.system) = (None, None);
    old.save(&folder).expect("save");
    let before = asked(&server).len();
    let handle = agent::start(launch).expect("start");
    wait_until(&handle, "ready", |v| v.phase == Phase::Ready);
    say(&handle, "And now?");
    assert_eq!(
        notices(&handle),
        ["resumed"],
        "nothing the user has to know"
    );
    assert_eq!(asked(&server).len() - before, 2);
    handle.send(Input::Close);
}

/// TermOS ended while a tool ran, or the harness stopped the task: the call
/// has no result, which every provider refuses.
#[test]
fn a_call_that_never_ended_gets_a_result() {
    let block = |id: &str| Block::ToolUse {
        id: id.into(),
        name: "run_command".into(),
        input: json!({"command": "make"}),
    };
    let result = |id: &str| Block::ToolResult {
        tool_use_id: id.into(),
        content: "exit code 0".into(),
        is_error: false,
    };
    let message = |role, content| Message { role, content };
    for kind in [ProviderKind::OpenaiCompatible, ProviderKind::Anthropic] {
        let dir = tempfile::tempdir().expect("tempdir");
        project(dir.path(), 1, 100);
        let (server, _) = match kind {
            ProviderKind::Anthropic => Anthropic::new(100_000, |_| Step::Say("I see.")).start(),
            _ => Chat::new(100_000, |_| Step::Say("I see.")).start(),
        };
        let mut launch = launch(dir.path(), &server.base, kind);
        let folder = history::dir(&launch.paths.state_dir);
        let text = |t: &str| Block::Text { text: t.into() };
        let saved = Saved {
            version: 1,
            id: "20261226-101500-0a1b2c".into(),
            provider: "lab".into(),
            model: MODEL.into(),
            messages: vec![
                message(Role::User, vec![text("Build it")]),
                message(Role::Assistant, vec![block("a"), block("b")]),
                // An older TermOS went on after it had been stopped here.
                message(Role::User, vec![result("a"), text("And?")]),
                // An empty answer, which it kept.
                message(Role::Assistant, vec![text("")]),
                message(Role::User, vec![text("Again")]),
                message(Role::Assistant, vec![text(" \n"), block("c")]),
            ],
            ..Saved::default()
        };
        saved.save(&folder).expect("save");
        launch.resume = Some(saved.id.clone());
        let handle = agent::start(launch).expect("start");
        wait_until(&handle, "ready", |v| v.phase == Phase::Ready);
        let states: Vec<ToolState> = {
            let v = handle.view.lock().expect("view");
            let tools = v.items.iter().filter_map(|i| match i {
                Item::Tool(t) => Some(t.state.clone()),
                _ => None,
            });
            tools.collect()
        };
        assert_eq!(
            states,
            [ToolState::Done, ToolState::Cancelled, ToolState::Cancelled]
        );
        say(&handle, "Go on");
        assert_eq!(notices(&handle), ["resumed"], "{kind}");
        handle.send(Input::Close);
        let sent = asked(&server).pop().expect("one").to_string();
        assert_eq!(
            sent.matches("cancelled: this call was stopped").count(),
            2,
            "{sent}"
        );
        assert!(sent.contains("Again"));
    }
}

/// A stand-in that always says the same.
fn says(events: Vec<String>) -> MockServer {
    MockServer::start_on_thread(move |req| {
        if req.path.ends_with("/models") {
            return Answer::Json(404, String::new());
        }
        let body = req.json();
        if let Some(wrong) = malformed_chat(&body["messages"]) {
            return error(400, &format!("malformed: {wrong}"));
        }
        Answer::Stream(events.clone())
    })
}

fn chunk(delta: Value, finish: Option<&str>) -> String {
    format!(
        "data: {}\n\n",
        json!({"choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})
    )
}

/// A part of an answer is said to be one, whether the reply or the window was
/// at its end.
#[test]
fn a_cut_off_answer_is_said_to_be_one() {
    for (window, used, why) in [
        (
            8192,
            900,
            "a reply may have (`max-tokens` in the provider's table). ",
        ),
        (
            8192,
            8000,
            "the conversation fills all that the model takes. ",
        ),
        // Nobody knows which.
        (0, 8000, " table), or all that the model takes. "),
    ] {
        let dir = tempfile::tempdir().expect("tempdir");
        project(dir.path(), 1, 100);
        let server = says(vec![
            chunk(json!({"content": "All 3 tests pass and"}), Some("length")),
            format!(
                "data: {}\n\n",
                json!({"choices": [], "usage": {"prompt_tokens": used - 100, "completion_tokens": 100}})
            ),
            "data: [DONE]\n\n".into(),
        ]);
        let mut launch = launch(dir.path(), &server.base, ProviderKind::OpenaiCompatible);
        let lab = launch.agents.providers.get_mut("lab").expect("lab");
        lab.context = NonZeroU32::new(window);
        let answer = ask(launch.clone(), "Do they pass?").expect("a part");
        assert_eq!(answer.text, "All 3 tests pass and");
        let cut = answer.cut_off.expect("said");
        assert!(
            cut.starts_with("The answer is cut off: ") && format!("{cut} ").contains(why),
            "{cut}"
        );
        assert!(!cut.contains("Send a message"));

        let handle = agent::start(launch).expect("start");
        wait_until(&handle, "ready", |v| v.phase == Phase::Ready);
        say(&handle, "Do they pass?");
        assert!(notices(&handle)[0].ends_with("Send a message to go on."));
        let v = handle.view.lock().expect("view");
        assert!(matches!(
            v.attention(),
            Some(termos_core::app::AppAttention::Failed(_))
        ));
        drop(v);
        // It is in the conversation, and goes on.
        say(&handle, "Go on");
        let sent = asked(&server).pop().expect("one");
        assert_eq!(messages(&sent)[2]["content"], "All 3 tests pass and");
        handle.send(Input::Close);
    }
}

/// A filter can break off a reply after a call was given: it is not run, the
/// turn has failed, and the conversation goes on.
#[test]
fn a_call_of_a_declined_reply_is_not_run() {
    let dir = tempfile::tempdir().expect("tempdir");
    project(dir.path(), 1, 100);
    let call = json!({"index": 0, "id": "c1", "type": "function",
        "function": {"name": "list_dir", "arguments": "{}"}});
    let server = says(vec![
        chunk(json!({"tool_calls": [call]}), Some("content_filter")),
        "data: [DONE]\n\n".into(),
    ]);
    let launch = launch(dir.path(), &server.base, ProviderKind::OpenaiCompatible);
    let handle = agent::start(launch).expect("start");
    wait_until(&handle, "ready", |v| v.phase == Phase::Ready);
    say(&handle, "What is there?");
    let v = handle.view.lock().expect("view");
    assert!(matches!(
        v.attention(),
        Some(termos_core::app::AppAttention::Failed(_))
    ));
    drop(v);
    assert_eq!(notices(&handle), ["the model declined (content filter)"]);
    say(&handle, "Go on");
    let asks = asked(&server);
    assert_eq!(asks.len(), 2, "no round of its own for the call");
    let sent = messages(&asks[1]).to_vec();
    assert_eq!(sent[3]["role"], "tool", "{sent:#?}");
    assert!(
        sent[3]["content"]
            .as_str()
            .is_some_and(|t| t.contains("cancelled"))
    );
    handle.send(Input::Close);
}

/// Reasoning alone, or nothing: servers refuse an empty message afterwards.
#[test]
fn an_empty_answer_is_not_kept() {
    for (delta, finish) in [
        (json!({"reasoning_content": "Hm."}), "length"),
        (json!({"reasoning_content": "Hm."}), "stop"),
        (json!({"content": ""}), "stop"),
    ] {
        let dir = tempfile::tempdir().expect("tempdir");
        project(dir.path(), 1, 100);
        let server = says(vec![chunk(delta, Some(finish)), "data: [DONE]\n\n".into()]);
        let launch = launch(dir.path(), &server.base, ProviderKind::OpenaiCompatible);
        assert!(ask(launch.clone(), "Well?").is_err());
        let state = launch.paths.state_dir.clone();
        let handle = agent::start(launch).expect("start");
        wait_until(&handle, "ready", |v| v.phase == Phase::Ready);
        say(&handle, "Well?");
        say(&handle, "And now?");
        let said = notices(&handle);
        assert!(!said.concat().contains("malformed"), "{said:?}");
        assert_eq!(said.len(), 2, "each is said: {said:?}");
        let saved = close(&handle, &state);
        assert_eq!(saved.messages.len(), 1);
        assert_eq!(saved.messages[0].text(), "Well?\n\nAnd now?");
    }
}

/// What the user said is never left out. When that alone is too long, the
/// window says so, each time, and offers a new conversation.
#[test]
fn a_conversation_that_cannot_get_shorter_says_so() {
    use termos_core::app::App as _;
    use termos_core::input::{KeyCode, KeyEvent};
    let dir = tempfile::tempdir().expect("tempdir");
    project(dir.path(), 1, 3000);
    let (server, seen) = Chat::new(8192, reader(1)).start();
    let launch = launch(dir.path(), &server.base, ProviderKind::OpenaiCompatible);
    let mut window = termos_ai::ui::AgentWindow::start(launch.clone()).expect("start");
    let screen = |w: &mut termos_ai::ui::AgentWindow| {
        let area = ratatui_core::layout::Rect::new(0, 0, 70, 24);
        let mut buf = ratatui_core::buffer::Buffer::empty(area);
        w.render(area, &mut buf, &termos_render::theme::Theme::default());
        let cells: Vec<&str> = buf.content().iter().map(|c| c.symbol()).collect();
        let rows = cells.chunks(70).map(|r| r.concat().trim_end().to_owned());
        rows.collect::<Vec<_>>()
    };
    let shows = |w: &mut termos_ai::ui::AgentWindow, what: &str| {
        let start = Instant::now();
        loop {
            w.catch_up();
            let rows = screen(w);
            let words = rows
                .join(" ")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            if words.contains(what) {
                return rows;
            }
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "no {what}: {rows:#?}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    let send = |w: &mut termos_ai::ui::AgentWindow, text: &str| {
        shows(w, " ─ "); // not busy any more
        while screen(w)[22].contains("Esc cancels") {
            std::thread::sleep(Duration::from_millis(10));
        }
        w.handle_paste(text);
        w.handle_key(KeyEvent::plain(KeyCode::Enter));
    };
    shows(&mut window, "Enter sends");
    send(&mut window, "Read it");
    shows(&mut window, "All read.");
    // Longer than all that the model takes.
    let long = "no end to this ".repeat(3000);
    send(&mut window, &long);
    const FULL: &str = "Nothing more of it can be left out: send `n` to start a new one";
    shows(&mut window, FULL);
    let tries = seen.refused();
    assert_eq!(tries, 1, "there was nothing to try again with");
    // The old result went, the user's words did not.
    let sent = asked(&server).pop().expect("one").to_string();
    assert!(
        sent.contains(LEFT_OUT) && sent.contains(&long),
        "{}",
        sent.len()
    );
    // Another message is no shorter: said again, not tried without end.
    send(&mut window, "short");
    shows(&mut window, "› short");
    let start = Instant::now();
    loop {
        let rows = shows(&mut window, FULL);
        let at = |what: &str| rows.iter().rposition(|r| r.contains(what));
        if at("! The conversation is too long") > at("› short") {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(30), "{rows:#?}");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(seen.refused() - tries, 1);
    let rows = shows(&mut window, "n and Enter: a new conversation");
    assert!(rows[22].contains("n and Enter"), "{rows:#?}");

    // `n` alone starts one, with what had no answer on the line.
    send(&mut window, "n");
    let rows = shows(&mut window, "Ask the agent to do something");
    assert!(rows[23].contains("› short"), "{rows:#?}");
    window.handle_key(KeyEvent::ctrl('u'));
    send(&mut window, "Read it");
    shows(&mut window, "All read.");
    let sent = asked(&server).pop().expect("one");
    assert_eq!(messages(&sent).len(), 4, "a new one");
    // There, an `n` is a message like any other.
    send(&mut window, "n");
    shows(&mut window, "› n");
    let saved = history::list(&history::dir(&launch.paths.state_dir));
    assert_eq!(saved.len(), 2, "the old one is still there");
}

/// One paste that is too long is no reason to lose a conversation: `u` takes it
/// back, and all is as it was before, also what had been left out for it.
#[test]
fn a_long_message_is_taken_back() {
    use termos_core::app::App as _;
    use termos_core::input::{KeyCode, KeyEvent};
    let dir = tempfile::tempdir().expect("tempdir");
    project(dir.path(), 1, 3000);
    let (server, seen) = Chat::new(8192, reader(1)).start();
    let launch = launch(dir.path(), &server.base, ProviderKind::OpenaiCompatible);
    let folder = history::dir(&launch.paths.state_dir);
    let handle = agent::start(launch.clone()).expect("start");
    wait_until(&handle, "the window", |v| v.window == Some(8192));
    let mut window = termos_ai::ui::AgentWindow::attach(handle.clone());
    let enter = |w: &mut termos_ai::ui::AgentWindow| {
        w.handle_key(KeyEvent::plain(KeyCode::Enter));
    };
    let is_full = |full: bool| wait_until(&handle, "how full it is", |v| v.full == full);
    let id = handle.view.lock().expect("view").session_id.clone();
    let saved = || Saved::load(&folder, &id).expect("saved");
    let shown = || format!("{:?}", handle.view.lock().expect("view").items);

    // `u` is a message like any other while there is nothing to take back.
    window.handle_paste("u");
    enter(&mut window);
    wait_until(&handle, "the answer", |v| v.finished.is_some());
    let (before, items) = (saved(), shown());
    assert_eq!(before.messages.len(), 4);

    let long = "no end to this ".repeat(3000);
    say(&handle, &long);
    is_full(true);
    let said = notices(&handle);
    let error = said.last().expect("an error");
    assert!(error.contains("send `n` to start a new one"), "{error}");
    assert!(error.ends_with(" Or send `u` to take your last message back."));
    assert!(!saved().shortened.is_empty(), "the old result went for it");
    // What comes after it cannot be answered either, and is taken back first.
    say(&handle, "short");
    assert_eq!(seen.refused(), 2);
    let screen = {
        let area = ratatui_core::layout::Rect::new(0, 0, 100, 24);
        let mut buf = ratatui_core::buffer::Buffer::empty(area);
        window.render(area, &mut buf, &termos_render::theme::Theme::default());
        let cells: Vec<&str> = buf.content().iter().map(|c| c.symbol()).collect();
        cells.concat()
    };
    assert!(screen.contains("n and Enter: a new conversation · u and Enter: take it back"));
    for text in ["short", &long] {
        window.handle_paste("u");
        enter(&mut window);
        let of_it = |i: &Item| matches!(i, Item::User(t) if t == text);
        wait_until(&handle, "it to be gone", |v| !v.items.iter().any(of_it));
        assert_eq!(window.input(), text);
        window.handle_key(KeyEvent::ctrl('u'));
    }
    is_full(false);
    assert_eq!(shown(), items);
    let after = Saved {
        updated: before.updated.clone(),
        ..saved()
    };
    assert_eq!(after, before);
    assert_eq!(window.attention(), None);

    // The conversation goes on, with the old result.
    say(&handle, "And now?");
    let sent = asked(&server).pop().expect("one");
    let last = messages(&sent);
    assert_eq!(last.len(), 6);
    assert!(!sent.to_string().contains(LEFT_OUT));
    assert_eq!(last[5]["content"], "And now?");
    handle.send(Input::Close);

    // Nothing was said in one whose only message was taken back.
    let handle = agent::start(launch).expect("start");
    wait_until(&handle, "the window", |v| v.window == Some(8192));
    say(&handle, &long);
    assert_eq!(history::list(&folder).len(), 2);
    handle.send(Input::TakeBack);
    wait_until(&handle, "it to be gone", |v| v.items.is_empty() && !v.full);
    assert_eq!(history::list(&folder).len(), 1);
    handle.send(Input::Close);
}

/// Without a saved conversation it works the same.
#[test]
fn nothing_is_written_where_nothing_is_kept() {
    let dir = tempfile::tempdir().expect("tempdir");
    project(dir.path(), 20, 6000);
    let (server, seen) = Chat::new(16_384, reader(20)).start();
    let mut launch = launch(dir.path(), &server.base, ProviderKind::OpenaiCompatible);
    launch.agents.history = false;
    let state = launch.paths.state_dir.clone();
    assert_eq!(
        ask(launch, "Read them all").expect("answered").text,
        "All read."
    );
    assert_eq!(seen.refused(), 0);
    assert!(
        asked(&server)
            .pop()
            .expect("one")
            .to_string()
            .contains(LEFT_OUT)
    );
    assert!(history::list(&history::dir(&state)).is_empty());
}

/// A search with too many matches keeps its first ones, and the rest can be
/// read, also by an agent that may only read.
#[test]
fn what_was_cut_can_be_read_in_full() {
    let dir = tempfile::tempdir().expect("tempdir");
    project(dir.path(), 4, 6000);
    let mut chat = Chat::new(8192, |_| Step::Say("Seen."));
    chat.next = Some(Box::new(|results| match results {
        [] => Some(("search_code", json!({"pattern": "compute"}))),
        [first] => {
            let told = first.split_once("read_output with run \"").expect("told").1;
            let (run, rest) = told.split_once("\", from line ").expect("the line");
            let line = rest.split_once(' ').expect("a number").0;
            let line: usize = line.parse().expect("a number");
            Some(("read_output", json!({"run": run, "from": line})))
        }
        _ => None,
    }));
    let (server, seen) = chat.start();
    let launch = launch(dir.path(), &server.base, ProviderKind::OpenaiCompatible);
    let answer = ask(launch, "Where?").expect("answered");
    assert_eq!((answer.text.as_str(), seen.refused()), ("Seen.", 0));
    assert!(answer.refused.is_empty(), "{:?}", answer.refused);
    let last = asked(&server).pop().expect("one");
    let results: Vec<&str> = messages(&last)
        .iter()
        .filter(|m| m["role"] == "tool")
        .filter_map(|m| m["content"].as_str())
        .collect();
    let [found, rest] = results[..] else {
        panic!("{results:?}");
    };
    assert!(found.len() <= 8192 * 3 / 4 && rest.len() <= 8192 * 3 / 4);
    let tools = last["tools"].as_array().expect("tools");
    let offered = |t: &Value| t["function"]["name"] == "read_output";
    assert!(tools.iter().any(offered), "it knows how");
    // The start of it, and what comes right after that.
    let last_shown = found.lines().rev().nth(1).expect("a match");
    let whole = |l: &str| l.starts_with('f') && l.ends_with(");");
    assert!(
        whole(found.lines().next().expect("a match")) && whole(last_shown),
        "{found}"
    );
    let next = rest.lines().nth(1).expect("a line");
    let number =
        |l: &str| -> Option<usize> { l.split_once(".txt:")?.1.split(':').next()?.parse().ok() };
    let (a, b) = (number(last_shown), number(next));
    assert!(
        b == Some(1) || a.map(|a| a + 1) == b,
        "{last_shown} / {next}"
    );
}

/// The model came from the profile, so nobody has looked at the list yet. When
/// it is there, what it costs is known, for what was used before, too.
#[test]
fn a_price_in_the_list_is_used() {
    let dir = tempfile::tempdir().expect("tempdir");
    project(dir.path(), 1, 100);
    let server = MockServer::start_on_thread(|req| {
        if req.path.ends_with("/models") {
            let list = json!({"data": [
                {"id": "other", "pricing": {"prompt": "1", "completion": "1"}},
                {"id": MODEL, "context_length": 8192, "pricing": {"prompt": "0.001", "completion": "0.002"}},
            ]});
            // It is there some time after the first answer.
            let mut slowly = vec![" ".to_owned(); 400];
            slowly.push(list.to_string());
            return Answer::Stream(slowly);
        }
        let usage =
            json!({"choices": [], "usage": {"prompt_tokens": 100, "completion_tokens": 10}});
        Answer::Stream(vec![
            chunk(json!({"content": "Yes."}), Some("stop")),
            format!("data: {usage}\n\n"),
            "data: [DONE]\n\n".into(),
        ])
    });
    let mut launch = launch(dir.path(), &server.base, ProviderKind::OpenaiCompatible);
    let journal = Arc::new(termos_core::journal::Journal::new(
        &launch.paths.state_dir,
        7,
    ));
    launch.journal = Some(Arc::clone(&journal));
    let handle = agent::start(launch).expect("start");
    wait_until(&handle, "ready", |v| v.phase == Phase::Ready);
    say(&handle, "ready?");
    assert_eq!(handle.view.lock().expect("view").cost, None);
    let costs = |v: &agent::View, dollars: f64| v.cost.is_some_and(|c| (c - dollars).abs() < 1e-9);
    wait_until(&handle, "the price", |v| costs(v, 0.12));
    say(&handle, "and now?");
    wait_until(&handle, "the cost", |v| costs(v, 0.24));
    let lists = server
        .requests()
        .iter()
        .filter(|r| r.method == "GET")
        .count();
    assert_eq!(lists, 1);
    let last = journal
        .read(0)
        .into_iter()
        .rev()
        .find_map(|r| match r.event {
            termos_core::journal::Event::Usage { cost, .. } => Some(cost),
            _ => None,
        });
    assert_eq!(last, Some(Some(0.12)));
    handle.send(Input::Close);
}

/// The router chooses the context when it starts a model, and there can be
/// less memory then than when it said what it would be. Its list says it once
/// the model runs; the window does not wait for a refusal.
#[test]
fn the_window_of_a_local_model_is_what_it_was_started_with() {
    for listed in [true, false] {
        let dir = tempfile::tempdir().expect("tempdir");
        project(dir.path(), 1, 100);
        let runs = Arc::new(AtomicUsize::new(0));
        let server = MockServer::start_on_thread(move |req| {
            if req.path.ends_with("/health") {
                return Answer::Json(200, "{}".into());
            }
            if req.path.ends_with("/models") {
                let less = listed && runs.load(Ordering::SeqCst) > 0;
                let context = if less { 8192 } else { 65_536 };
                let list = json!({"data": [{"id": MODEL, "context_length": context}]});
                return Answer::Json(200, list.to_string());
            }
            if runs.fetch_add(1, Ordering::SeqCst) > 0 {
                let e = json!({"error": {"type": "exceed_context_size_error", "message": "too long", "n_prompt_tokens": 9000, "n_ctx": 8192}});
                return Answer::Json(400, e.to_string());
            }
            Answer::Stream(vec![
                chunk(json!({"content": "Yes."}), Some("stop")),
                "data: [DONE]\n\n".into(),
            ])
        });
        let mut launch = launch(dir.path(), &server.base, ProviderKind::Local);
        let lab = launch.agents.providers.get_mut("lab").expect("lab");
        (lab.base_url, lab.key) = (None, None);
        let router = termos_core::models_endpoint::ModelsEndpoint {
            url: format!("{}/v1", server.base),
            token: SecretString::from("token".to_owned()),
            pid: 1,
        };
        termos_core::models_endpoint::write(&launch.paths, &router).expect("write");
        let handle = agent::start(launch).expect("start");
        wait_until(&handle, "the window", |v| v.window == Some(65_536));
        say(&handle, "ready?");
        if !listed {
            assert_eq!(handle.view.lock().expect("view").window, Some(65_536));
            say(&handle, "and now?");
        }
        wait_until(&handle, "the real window", |v| v.window == Some(8192));
        handle.send(Input::Close);
    }
}

fn lab_takes(launch: &mut Launch, tokens: u32) {
    let lab = launch.agents.providers.get_mut("lab").expect("lab");
    lab.context = NonZeroU32::new(tokens);
}

/// Ollama reads the end of what it is sent, and gives an answer. The numbers
/// tell, and then what to do.
#[test]
fn a_server_that_reads_less_is_noticed() {
    let dir = tempfile::tempdir().expect("tempdir");
    project(dir.path(), 12, 6000);
    let mut chat = Chat::new(1 << 20, reader(12));
    (chat.listed, chat.reads) = (false, 4096);
    let (server, _) = chat.start();
    let mut launch = launch(dir.path(), &server.base, ProviderKind::OpenaiCompatible);
    let answer = ask(launch.clone(), "Read them all").expect("answered");
    let told = |a: &agent::Answer| {
        let less = |n: &&String| n.starts_with("lab seems to have read only the end of");
        a.notes.iter().filter(less).cloned().collect::<Vec<_>>()
    };
    let said = told(&answer);
    assert_eq!(said.len(), 1, "once: {:?}", answer.notes);
    assert!(
        said[0].contains("Set `context` in [agents.providers.lab]"),
        "{}",
        said[0]
    );

    // Then it is never sent more than it reads.
    lab_takes(&mut launch, 4096);
    let before = asked(&server).len();
    let answer = ask(launch.clone(), "Read them all").expect("answered");
    assert!(told(&answer).is_empty(), "{:?}", answer.notes);
    for body in &asked(&server)[before..] {
        assert!(count(&body["messages"], 3.8) + count(&body["tools"], 3.8) < 4096);
    }
    // Unless the user says more than that.
    let answer = ask(launch.clone(), &"no end to this ".repeat(2000)).expect("answered");
    let said = told(&answer);
    assert!(
        said.len() == 1 && said[0].ends_with("start a new one."),
        "{said:?}"
    );
    // In a window it says how, and `n` does it.
    let handle = agent::start(launch.clone()).expect("start");
    wait_until(&handle, "ready", |v| v.phase == Phase::Ready);
    say(&handle, &"no end to this ".repeat(2000));
    let said = notices(&handle);
    let how = "Nothing more can be left out: send `n` to start a new one.";
    assert!(said.iter().any(|n| n.ends_with(how)), "{said:?}");
    let v = handle.view.lock().expect("view");
    assert!(v.full && !v.takes_back, "it has an answer");
    drop(v);
    handle.send(Input::Close);

    // `context` says more than the server was started with: a new conversation
    // would have the same fault, so that is not what is said.
    lab_takes(&mut launch, 32_768);
    let answer = ask(launch.clone(), "Read them all").expect("answered");
    let said = told(&answer);
    assert_eq!(said.len(), 1, "{:?}", answer.notes);
    assert!(
        said[0].contains("should take 32768") && !said[0].contains("start a new one"),
        "{}",
        said[0]
    );
    lab_takes(&mut launch, 4096);

    // One that counts more than `context` says: most likely that is wrong, and
    // the model has read all of it.
    let mut chat = Chat::new(1 << 20, reader(1));
    chat.listed = false;
    let (server, _) = chat.start();
    let lab = launch.agents.providers.get_mut("lab").expect("lab");
    lab.base_url = Some(format!("{}/v1", server.base));
    let answer = ask(launch.clone(), &"no end to this ".repeat(1500)).expect("answered");
    assert!(told(&answer).is_empty(), "{:?}", answer.notes);
    let more = |n: &&String| n.contains("more than the model is said to take (4096).");
    assert_eq!(answer.notes.iter().filter(more).count(), 1);
    assert!(
        answer
            .notes
            .concat()
            .contains("set `context` in [agents.providers.lab]"),
        "{:?}",
        answer.notes
    );

    // One that reads all of it is not suspected, although it does not count
    // reasoning again.
    let mut chat = Chat::new(1 << 20, reader(12));
    (chat.listed, chat.thinks) = (false, 9000);
    let (server, _) = chat.start();
    let lab = launch.agents.providers.get_mut("lab").expect("lab");
    (lab.base_url, lab.context) = (Some(format!("{}/v1", server.base)), None);
    let answer = ask(launch, "Read them all").expect("answered");
    assert!(answer.notes.is_empty(), "{:?}", answer.notes);
}
