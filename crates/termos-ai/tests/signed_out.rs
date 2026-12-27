// SPDX-License-Identifier: GPL-3.0-or-later
//! An agent's window whose MCP server wants a sign-in (D-161): what it says,
//! the key for it, and that the server is there afterwards in the same
//! conversation. And that no token is written down on all of that way.

mod common;

use std::io::Write;
use std::sync::{Arc, Mutex};

use common::long::{notices, wait_until};
use common::service::{Service, Ways};
use common::window::{Desk, sign_in};
use serde_json::Value;
use termos_ai::agent::{self, Item, Phase};
use termos_core::app::{App as _, AppEffect};
use termos_core::input::{KeyCode, KeyEvent};
use tracing_subscriber::Layer as _;
use tracing_subscriber::layer::SubscriberExt as _;

/// The tools of the last request to the model.
fn offered(desk: &Desk) -> Vec<String> {
    let asked = desk.model.requests();
    let last = asked.iter().rfind(|r| r.path.ends_with("completions"));
    let body: Value = last.expect("a request").json();
    let tools = body["tools"].as_array().expect("tools").iter();
    let names = tools.filter_map(|t| t["function"]["name"].as_str());
    let of_servers = names.filter(|n| n.starts_with("mcp__"));
    of_servers.map(str::to_owned).collect()
}

/// Which tools the saved conversation says it has.
fn tools_kept(desk: &Desk) -> String {
    let id = desk.view(|v| v.session_id.clone());
    let dir = termos_ai::history::dir(&desk.launch.paths.state_dir);
    let saved = termos_ai::history::Saved::load(&dir, &id).expect("saved");
    saved.tools_hash.expect("a hash")
}

const WANTS: &str = "tracker wants you to sign in: Ctrl+L.";

#[test]
fn a_server_is_connected_again_after_the_sign_in() {
    let s = Service::start(Ways::default());
    let mut desk = Desk::new(&s.url());
    assert_eq!(desk.notices(), [WANTS]);
    let rows = desk.rows().join("\n");
    assert!(rows.contains("Ctrl+L signs in to tracker"), "{rows}");
    // It works without the server meanwhile.
    desk.say("hello");
    desk.done();
    assert_eq!(offered(&desk), Vec::<String>::new());
    let id = desk.view(|v| v.session_id.clone());
    let tools_before = tools_kept(&desk);

    let effect = desk.window.handle_key(KeyEvent::ctrl('l'));
    assert_eq!(effect, AppEffect::Command("mcp.login tracker".into()));
    // Looking without a new sign-in asks the server nothing.
    let before = s.requests("/mcp").len();
    desk.window.focused();
    desk.say("still there?");
    desk.done();
    assert_eq!(s.requests("/mcp").len(), before);

    sign_in(&desk, &s.url());
    // The keys come back from the window where they signed in.
    desk.window.focused();
    desk.wait("the server", |v| v.sign_in.is_none());
    let connected = "tracker is connected: 1 tool.".to_owned();
    assert_eq!(desk.notices(), [WANTS.to_owned(), connected.clone()]);
    assert_eq!(desk.phase(), Phase::Ready);
    desk.say("find it");
    let read = desk.done();
    assert_eq!(offered(&desk), ["mcp__tracker__find"]);
    assert!(
        read.last().is_some_and(|r| r.contains("found it")),
        "{read:?}"
    );
    // The same conversation: what was said before is still in it.
    assert_eq!(desk.view(|v| v.session_id.clone()), id);
    let asked = desk.model.requests();
    let last = asked.iter().rfind(|r| r.path.ends_with("completions"));
    assert!(last.expect("a request").body.contains("still there?"));
    // Kept with it, so that it is known when it is resumed.
    assert_ne!(tools_kept(&desk), tools_before);
    // Ctrl+L is nothing any more.
    assert_eq!(desk.window.handle_key(KeyEvent::ctrl('l')), AppEffect::None);

    // The service ends it, in the middle of the work.
    s.ends_sign_in();
    desk.say("once more");
    let read = desk.done();
    let read = read.last().expect("a result");
    assert!(
        read.contains("the user has to sign in there first"),
        "{read}"
    );
    let ended = "The sign-in to tracker has ended: Ctrl+L.".to_owned();
    assert_eq!(desk.notices().last(), Some(&ended));
    sign_in(&desk, &s.url());
    // Without a look at the window: the next message finds it.
    desk.say("and now?");
    let read = desk.done();
    assert!(
        read.last().is_some_and(|r| r.contains("found it")),
        "{read:?}"
    );
    assert_eq!(desk.notices().last(), Some(&connected));
    // It was known there already.
    assert_eq!(s.known().registered.len(), 1);
}

/// It answers anybody who asks for its tools, and wants a sign-in for them.
#[test]
fn a_server_can_want_it_only_for_its_tools() {
    let s = Service::start(Ways {
        open: &["server/discover", "tools/list"],
        ..Ways::default()
    });
    let mut desk = Desk::new(&s.url());
    assert_eq!(desk.notices(), Vec::<String>::new());
    desk.say("find it");
    let read = desk.done();
    assert!(read[0].contains("has to sign in there first"), "{read:?}");
    assert_eq!(desk.notices(), [WANTS]);
    sign_in(&desk, &s.url());
    desk.window.focused();
    desk.wait("the server", |v| v.sign_in.is_none());
    desk.say("find it");
    assert!(desk.done()[1].contains("found it"));
}

/// It lets anybody in, and shows its tools to nobody.
#[test]
fn a_server_can_want_it_for_the_list_of_its_tools() {
    let s = Service::start(Ways {
        open: &["server/discover"],
        ..Ways::default()
    });
    let mut desk = Desk::new(&s.url());
    assert_eq!(desk.notices(), [WANTS]);
    sign_in(&desk, &s.url());
    desk.window.focused();
    desk.wait("the server", |v| v.sign_in.is_none());
    desk.say("find it");
    assert!(desk.done()[0].contains("found it"));
}

/// The sign-in is good and not enough. Until there is another one, the server
/// is not asked again and again.
#[test]
fn missing_rights_are_named_once() {
    let s = Service::start(Ways::default());
    let mut desk = Desk::new(&s.url());
    sign_in(&desk, &s.url());
    s.change(|w| w.wants_scope = Some("issues:write"));
    desk.say("find it");
    let read = desk.done();
    assert_eq!(read, Vec::<String>::new(), "it had no tools yet");
    let needs = "tracker needs more rights. Set scopes = [\"read\", \"issues:write\"] for it in \
                 the config, then Ctrl+L.";
    assert_eq!(desk.notices(), [WANTS, needs]);
    let before = s.requests("/mcp").len();
    desk.window.focused();
    desk.say("and now?");
    desk.done();
    assert_eq!(s.requests("/mcp").len(), before);
    assert_eq!(desk.notices(), [WANTS, needs]);
}

/// To say that the sign-in has ended would send the user round in circles.
#[test]
fn a_server_that_takes_no_sign_in_is_named() {
    let s = Service::start(Ways::default());
    let mut desk = Desk::new(&s.url());
    sign_in(&desk, &s.url());
    s.change(|w| w.takes_none = true);
    desk.window.focused();
    let says = "tracker does not take your sign-in, though its service has just renewed it. \
                Ctrl+L signs in again.";
    desk.wait(
        "a word on it",
        |v| matches!(v.items.last(), Some(Item::Notice(t)) if t == says),
    );
    assert_eq!(desk.view(|v| v.sign_in.clone()), Some("tracker".into()));
}

/// It is down when the user comes back from the sign-in, and still is when
/// they come back from elsewhere. A message tries again, and so does another
/// sign-in.
#[test]
fn a_server_that_is_down_after_the_sign_in_is_named_once() {
    let s = Service::start(Ways::default());
    let mut desk = Desk::new(&s.url());
    sign_in(&desk, &s.url());
    s.change(|w| w.is_broken = true);
    let errors = |desk: &Desk| {
        let is_error = |i: &&Item| matches!(i, Item::Error(_));
        desk.view(|v| v.items.iter().filter(is_error).count())
    };
    let start = s.requests("/mcp").len();
    desk.window.focused();
    desk.wait("the error", |v| {
        matches!(v.items.last(), Some(Item::Error(_)))
    });
    let before = s.requests("/mcp").len();
    for _ in 0..3 {
        desk.window.focused();
    }
    desk.say("hello");
    desk.done();
    assert_eq!(errors(&desk), 2);
    // One more try, for the message.
    assert_eq!(s.requests("/mcp").len() - before, before - start);
    s.change(|w| w.is_broken = false);
    desk.say("find it");
    assert!(desk.done()[0].contains("found it"));
}

/// Esc does not have to wait for the server.
#[test]
fn esc_ends_a_turn_that_waits_for_a_server() {
    let s = Service::start(Ways::default());
    let mut desk = Desk::new(&s.url());
    sign_in(&desk, &s.url());
    s.change(|w| w.hangs = true);
    desk.say("find it");
    desk.wait("the try", |v| v.status.contains("connecting to tracker"));
    desk.window.handle_key(KeyEvent::plain(KeyCode::Esc));
    desk.wait("the end", |v| v.phase == Phase::Ready);
    assert!(desk.notices().contains(&"cancelled".to_owned()));
    // It was not the server's time that was up.
    let is_error = |i: &Item| matches!(i, Item::Error(_));
    assert!(!desk.view(|v| v.items.iter().any(is_error)));
    // What was said is said, and the conversation goes on.
    s.change(|w| w.hangs = false);
    desk.say("again");
    assert!(desk.done()[0].contains("found it"));
    let asked = desk.model.requests();
    let last = asked.iter().rfind(|r| r.path.ends_with("completions"));
    assert!(last.expect("a request").body.contains("find it"));
}

/// The secrets file is locked in this TermOS when the user comes back. What
/// they had typed is a message, and no part of the passphrase.
#[test]
fn a_passphrase_is_asked_for_beside_what_was_typed() {
    let s = Service::start(Ways::default());
    let mut desk = Desk::new(&s.url());
    desk.type_in("fix the");
    sign_in(&desk, &s.url());
    desk.launch.secrets.get().relock();
    desk.window.focused();
    desk.wait("the passphrase", |v| {
        matches!(v.phase, Phase::NeedPassphrase { .. })
    });
    desk.type_in("wrong");
    assert_eq!(desk.window.input(), "wrong");
    desk.key(KeyCode::Enter);
    desk.wait("another try", |v| {
        matches!(v.phase, Phase::NeedPassphrase { error: Some(_), .. })
    });
    desk.type_in("pass");
    desk.key(KeyCode::Enter);
    desk.wait("the server", |v| {
        v.sign_in.is_none() && v.phase == Phase::Ready
    });
    desk.type_in(" bug");
    assert_eq!(desk.window.input(), "fix the bug");
}

/// Only the server needs the passphrase: who does not have it at hand goes on
/// without that one, in this conversation and when an agent is opened.
#[test]
fn without_the_passphrase_it_goes_on_without_the_server() {
    let s = Service::start(Ways::default());
    let mut desk = Desk::new(&s.url());
    desk.type_in("fix the bug");
    sign_in(&desk, &s.url());
    desk.launch.secrets.get().relock();
    let locked = |v: &agent::View| matches!(v.phase, Phase::NeedPassphrase { .. });
    desk.window.focused();
    desk.wait("the passphrase", locked);
    let rows = desk.rows().join("\n");
    assert!(rows.contains("the MCP server tracker needs"), "{rows}");
    assert!(rows.contains("Esc goes on without tracker"), "{rows}");
    desk.type_in("wro");
    let effect = desk.key(KeyCode::Esc);
    assert_eq!(effect, AppEffect::Redraw);
    desk.wait("the prompt", |v| v.phase == Phase::Ready);
    desk.rows();
    assert_eq!(desk.window.input(), "fix the bug");
    let said = "tracker is left out: the secrets file is locked.";
    assert_eq!(
        desk.notices()
            .iter()
            .filter(|n| n.starts_with(said))
            .count(),
        1
    );
    // It is not asked again with each look and each message.
    desk.window.focused();
    desk.key(KeyCode::Enter);
    desk.wait("the answer", |v| {
        v.phase == Phase::Ready && v.used.is_some()
    });
    assert_eq!(offered(&desk), Vec::<String>::new());

    // The next agent begins with the question, and without it, too.
    let mut launch = desk.launch.clone();
    // A model that needs no key.
    launch.agents.providers.get_mut("lab").expect("lab").key = None;
    let handle = agent::start(launch).expect("a session");
    wait_until(&handle, "the passphrase", locked);
    handle.send(agent::Input::WithoutServer);
    wait_until(&handle, "a prompt", |v| v.phase == Phase::Ready);
    assert!(notices(&handle).iter().any(|n| n.starts_with(said)));
    assert!(s.calls("tools/list").is_empty());
    handle.send(agent::Input::Close);
}

/// Where a sign-in cannot be, it says why, and offers no key for it.
#[test]
fn a_key_that_would_not_help_is_not_offered() {
    let s = Service::start(Ways::default());
    let mut desk = Desk::with(&s.url(), |l| {
        let mut server = l.agents.mcp.remove("tracker").expect("it");
        server.scopes = Vec::new();
        l.agents.mcp.insert("my.tracker".into(), server);
        let profile = l.agents.profiles.get_mut("default").expect("it");
        profile.mcp_servers = vec!["my.tracker".into()];
    });
    let said = desk.notices();
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(
        said[0].contains("give it a name of at most 40 letters"),
        "{said:?}"
    );
    assert_eq!(desk.view(|v| v.sign_in.clone()), None);
    assert_eq!(desk.window.handle_key(KeyEvent::ctrl('l')), AppEffect::None);
}

/// The whole log of this program, at every level.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl Write for Log {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("lock").extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn files(dir: &std::path::Path, out: &mut String) {
    for e in std::fs::read_dir(dir).expect("a folder").flatten() {
        if e.path().is_dir() {
            files(&e.path(), out);
        } else {
            let bytes = std::fs::read(e.path()).unwrap_or_default();
            out.push_str(&String::from_utf8_lossy(&bytes));
        }
    }
}

/// Codes and tokens are in no log at any level, no audit record, no
/// conversation, not in the window and not in what the model reads, though the
/// server repeats what it was sent.
#[test]
fn no_token_is_written_anywhere() {
    let log = Log::default();
    let writer = log.clone();
    let lines = tracing_subscriber::fmt::layer()
        .with_writer(move || writer.clone())
        .with_filter(tracing_subscriber::filter::filter_fn(
            termos_core::log::may_be_logged,
        ));
    let all = tracing_subscriber::registry().with(lines);
    tracing::subscriber::set_global_default(all).expect("the only one here");
    tracing::trace!("the log works");

    let s = Service::start(Ways::default());
    let mut desk = Desk::new(&s.url());
    sign_in(&desk, &s.url());
    desk.say("find it");
    let first = desk.done();
    assert!(first[0].contains("found it with"), "{first:?}");
    s.ends_access();
    desk.say("find it again");
    desk.done();
    assert_eq!(s.known().renewals, 1);
    let errors = format!("{:?}", desk.rows_of(100, 60));
    // It repeats it in its refusals, too, also to who only connects.
    s.change(|w| w.is_broken = true);
    desk.say("and now?");
    desk.done();
    let agent = agent::start(desk.launch.clone()).expect("a session");
    wait_until(&agent, "the refusal", |v| v.phase == Phase::Ready);
    s.change(|w| w.is_broken = false);
    s.ends_sign_in();
    desk.say("and again");
    desk.done();
    let mut all = errors + &format!("{:?}", desk.rows_of(100, 60));
    all += &desk.view(|v| format!("{v:?}"));
    all += &format!("{:?}", desk.launch);
    for r in desk.model.requests() {
        all += &r.body;
    }
    files(desk.dir.path(), &mut all);
    let log = String::from_utf8_lossy(&log.0.lock().expect("lock")).into_owned();
    assert!(log.contains("the log works"));
    let given = s.known().given.clone();
    assert!(given.len() >= 5, "{given:?}");
    for secret in given {
        assert!(!all.contains(&secret), "{secret}");
        assert!(!log.contains(&secret), "{secret} in the log");
    }
}
