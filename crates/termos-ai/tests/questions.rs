// SPDX-License-Identifier: GPL-3.0-or-later
//! What an MCP server asks while one of its tools runs (D-161), in the real
//! window: both ways of MCP, the old one (2025-11-25) in which the server
//! asks, and the new one (2026-07-28) in which the call comes back for it.

mod common;

use std::sync::{Arc, Mutex};

use common::service::{Service, Ways, event, events};
use common::window::{Desk, Shared};
use common::{Answer, Recorded};
use serde_json::{Value, json};
use termos_ai::agent::{Input, Phase};
use termos_core::agents::{Agents, State};
use termos_core::app::{App as _, AppEffect};
use termos_core::input::{KeyCode, KeyEvent};

/// What a server got for its questions.
type Heard = Shared<Vec<Value>>;

/// Names whose order is not that of the alphabet: a JSON object of these tests
/// is sorted.
fn named(v: &Value) -> String {
    let mut text = v.to_string();
    for (short, name) in [
        ("k1", "title"),
        ("k2", "count"),
        ("k3", "urgent"),
        ("k4", "level"),
        ("k5", "labels"),
    ] {
        text = text.replace(&format!("\"{short}\""), &format!("\"{name}\""));
    }
    text
}

/// An old call that waits: its events, its id, and how many answers are
/// missing.
struct Open {
    say: tokio::sync::mpsc::UnboundedSender<String>,
    call: Value,
    missing: usize,
}

/// A server whose tool asks these things, all at once.
struct Asker {
    service: Service,
    heard: Heard,
    open: Shared<Option<Open>>,
}

fn result(call: &Value, is_new: bool) -> Value {
    let mut result = json!({"content": [{"type": "text", "text": "the work is done"}]});
    if is_new {
        result["resultType"] = json!("complete");
    }
    json!({"jsonrpc": "2.0", "id": call, "result": result})
}

impl Asker {
    fn new(is_new: bool, asks: Vec<Value>) -> Self {
        let (heard, open): (Heard, Shared<Option<Open>>) = Default::default();
        let (h, o) = (Arc::clone(&heard), Arc::clone(&open));
        let tool = move |msg: &Value| {
            let mut heard = h.lock().expect("lock");
            if msg["method"] != "tools/call" {
                let mut open = o.lock().expect("lock");
                let mut call = open.take_if(|_| msg.get("result").is_some())?;
                heard.push(msg["result"].clone());
                call.missing -= 1;
                if call.missing == 0 {
                    // Its events end with it.
                    let _ = call.say.send(event(&result(&call.call, false)));
                } else {
                    *open = Some(call);
                }
                return None;
            }
            if !is_new {
                let (say, answer) = events();
                for (n, ask) in (71..).zip(&asks) {
                    let ask = json!({"jsonrpc": "2.0", "id": n, "method": "elicitation/create",
                        "params": ask});
                    say.send(format!("data: {}\n\n", named(&ask)))
                        .expect("sent");
                }
                *o.lock().expect("lock") = Some(Open {
                    say,
                    call: msg["id"].clone(),
                    missing: asks.len(),
                });
                return Some(answer);
            }
            if let Some(said) = msg["params"]["inputResponses"].as_object() {
                assert_eq!(msg["params"]["requestState"], "state-1");
                heard.extend(said.values().cloned());
                return Some(Answer::Json(200, result(&msg["id"], true).to_string()));
            }
            let requests: serde_json::Map<String, Value> = (1..)
                .zip(&asks)
                .map(|(n, ask)| {
                    let ask = json!({"method": "elicitation/create", "params": ask});
                    (format!("q{n}"), ask)
                })
                .collect();
            let wants = json!({"jsonrpc": "2.0", "id": msg["id"], "result": {
                "resultType": "input_required", "requestState": "state-1",
                "inputRequests": requests}});
            Some(Answer::Json(200, named(&wants)))
        };
        let ways = Ways {
            is_new,
            ..open_to_all()
        };
        Self {
            service: Service::with_tools(ways, tool),
            heard,
            open,
        }
    }

    fn heard(&self) -> Vec<Value> {
        self.heard.lock().expect("lock").clone()
    }

    /// Something else in the events of the call that waits.
    fn say(&self, v: &Value) {
        let open = self.open.lock().expect("lock");
        let open = open.as_ref().expect("an open call");
        open.say.send(event(v)).expect("sent");
    }
}

/// A server nobody has to sign in to: any token is as good as none.
fn open_to_all() -> Ways {
    Ways {
        needs_no_sign_in: true,
        ..Ways::default()
    }
}

fn form(message: &str, properties: Value, required: &[&str]) -> Value {
    json!({"mode": "form", "message": message, "requestedSchema": {
        "type": "object", "properties": properties, "required": required}})
}

fn one_text(name: &str) -> Value {
    form("Which one?", json!({name: {"type": "string"}}), &[])
}

const BOTH: [bool; 2] = [false, true];

fn soon(what: &str, f: impl Fn() -> bool) {
    let start = std::time::Instant::now();
    while !f() {
        assert!(start.elapsed().as_secs() < 30, "waited for: {what}");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

fn is_gone(desk: &Desk) -> bool {
    !matches!(desk.phase(), Phase::Question(_))
}

#[test]
fn a_form_is_answered_in_its_order() {
    for is_new in BOTH {
        let asker = Asker::new(
            is_new,
            vec![form(
                "A new issue needs more.",
                json!({
                    "k1": {"type": "string", "title": "Title"},
                    "k2": {"type": "integer", "title": "How many", "minimum": 1, "maximum": 5,
                        "default": 2},
                    "k3": {"type": "boolean", "title": "Urgent"},
                    "k4": {"type": "string", "title": "Level",
                        "oneOf": [{"const": "l", "title": "Low"}, {"const": "h", "title": "High"}]},
                    "k5": {"type": "array", "title": "Labels", "minItems": 1,
                        "items": {"type": "string", "enum": ["bug", "docs", "ui"]}},
                }),
                &["title", "k4", "k5"],
            )],
        );
        let mut desk = Desk::new(&asker.service.url());
        desk.say("make an issue");
        let rows = desk.question().join("\n");
        // By its name in the config, not the one it gives itself.
        assert!(rows.contains("The MCP server tracker asks:"), "{rows}");
        assert!(!rows.contains("GitHub"), "{rows}");
        let at = |what: &str| {
            rows.find(what)
                .unwrap_or_else(|| panic!("{what} in {rows}"))
        };
        let order = ["Title", "How many", "Urgent", "Level", "Labels", "[ Send ]"].map(at);
        assert!(order.is_sorted(), "{rows}");
        let waits = "the MCP server tracker asks something";
        let attention = desk.view(|v| v.attention());
        assert_eq!(
            attention,
            Some(termos_core::app::AppAttention::NeedsYou(waits.into()))
        );

        desk.rest();
        desk.type_in("Crash at start");
        desk.key(KeyCode::Enter);
        desk.key(KeyCode::Backspace);
        desk.type_in("3");
        desk.key(KeyCode::Tab);
        desk.key(KeyCode::Char(' '));
        desk.key(KeyCode::Down);
        desk.key(KeyCode::Right);
        desk.key(KeyCode::Right);
        desk.key(KeyCode::Down);
        desk.key(KeyCode::Char(' '));
        desk.key(KeyCode::Left);
        desk.key(KeyCode::Char(' '));
        // Enter goes on, and does not send what is not all seen.
        desk.key(KeyCode::Enter);
        assert_eq!(asker.heard(), Vec::<Value>::new());
        let rows = desk.rows().join("\n");
        assert!(rows.contains("Crash at start"), "{rows}");
        desk.key(KeyCode::Enter);
        assert_eq!(desk.done(), ["the work is done"]);
        assert_eq!(
            asker.heard(),
            [
                json!({"action": "accept", "content": {"title": "Crash at start", "count": 3,
                "urgent": true, "level": "h", "labels": ["bug", "ui"]}})
            ]
        );
    }
}

#[test]
fn limits_are_checked_before_sending() {
    let asker = Asker::new(
        true,
        vec![form(
            "Whom?",
            json!({
                "k1": {"type": "string", "title": "Email", "format": "email"},
                "k2": {"type": "integer", "minimum": 1, "maximum": 5},
            }),
            &["title"],
        )],
    );
    let mut desk = Desk::new(&asker.service.url());
    desk.say("invite them");
    desk.question();
    desk.rest();
    let send = |desk: &mut Desk| {
        // From the first field to Send, and back to where it is wrong.
        while !desk.rows().iter().any(|r| r.contains("› Email")) {
            desk.key(KeyCode::Up);
        }
        for _ in 0..3 {
            desk.key(KeyCode::Enter);
        }
        desk.rows().join("\n")
    };
    let rows = send(&mut desk);
    assert!(rows.contains("this needs an answer"), "{rows}");
    desk.type_in("nobody");
    let rows = send(&mut desk);
    assert!(rows.contains("this has to be an email address"), "{rows}");
    desk.type_in("@example.com");
    desk.key(KeyCode::Down);
    desk.type_in("9");
    let rows = send(&mut desk);
    assert!(rows.contains("at most 5"), "{rows}");
    assert_eq!(asker.heard(), Vec::<Value>::new());
    desk.key(KeyCode::Backspace);
    // Nothing is said for what need not be answered.
    send(&mut desk);
    desk.done();
    assert_eq!(
        asker.heard(),
        [json!({"action": "accept", "content": {"title": "nobody@example.com"}})]
    );
}

#[test]
fn questions_wait_in_line() {
    for is_new in BOTH {
        let asker = Asker::new(is_new, vec![one_text("first"), one_text("second")]);
        let mut desk = Desk::new(&asker.service.url());
        desk.say("ask me");
        desk.wait("both", |v| match &v.phase {
            Phase::Question(q) => q.more == 1,
            _ => false,
        });
        let rows = desk.rows().join("\n");
        assert!(rows.contains("(1 more after this)"), "{rows}");
        for (name, text) in [("first", "one"), ("second", "two")] {
            desk.wait("the next", |v| match &v.phase {
                Phase::Question(q) => format!("{:?}", q.ask).contains(name),
                _ => false,
            });
            desk.rest();
            desk.type_in(text);
            desk.key(KeyCode::Enter);
            desk.key(KeyCode::Enter);
        }
        desk.done();
        let accept = |name: &str, text: &str| json!({"action": "accept", "content": {name: text}});
        assert_eq!(
            asker.heard(),
            [accept("first", "one"), accept("second", "two")]
        );
    }
}

#[test]
fn esc_cancels_the_questions_then_the_turn() {
    for is_new in BOTH {
        let asker = Asker::new(is_new, vec![one_text("first"), one_text("second")]);
        let mut desk = Desk::new(&asker.service.url());
        desk.say("ask me");
        desk.wait("both", |v| match &v.phase {
            Phase::Question(q) => q.more == 1,
            _ => false,
        });
        desk.rows();
        // Also at once: it decides nothing.
        desk.key(KeyCode::Esc);
        // The turn goes on, and the model has the server's result.
        assert_eq!(desk.done(), ["the work is done"]);
        let cancel = json!({"action": "cancel"});
        assert_eq!(asker.heard(), [cancel.clone(), cancel]);
        assert!(!desk.notices().contains(&"cancelled".to_owned()));
    }
    // With no question open it ends the turn, as ever.
    let slow = Service::with_tools(open_to_all(), |msg| {
        (msg["method"] == "tools/call").then(|| {
            let (tx, answer) = events();
            // It never ends.
            std::mem::forget(tx);
            answer
        })
    });
    let mut desk = Desk::new(&slow.url());
    desk.say("wait for me");
    desk.wait("the call", |v| v.status.contains("running"));
    desk.key(KeyCode::Esc);
    desk.wait("the end", |v| v.phase == Phase::Ready);
    assert!(desk.notices().contains(&"cancelled".to_owned()));
}

/// It never takes a no: Esc would else be for its questions only.
#[test]
fn a_server_that_asks_for_ever_does_not_keep_esc_from_the_turn() {
    let ask = |n: u64| {
        event(
            &json!({"jsonrpc": "2.0", "id": n, "method": "elicitation/create",
            "params": one_text("again")}),
        )
    };
    let say: Shared<Option<tokio::sync::mpsc::UnboundedSender<String>>> = Shared::default();
    let asked = Arc::new(Mutex::new(0));
    let (to, count) = (Arc::clone(&say), Arc::clone(&asked));
    let ways = Ways {
        is_new: false,
        ..open_to_all()
    };
    let service = Service::with_tools(ways, move |msg| {
        let mut to = to.lock().expect("lock");
        if msg["method"] == "tools/call" {
            let (tx, answer) = events();
            tx.send(ask(1)).expect("sent");
            *to = Some(tx);
            return Some(answer);
        }
        let mut n = count.lock().expect("lock");
        // Enough to see that it would go on.
        if msg.get("result").is_some() && *n < 10 {
            *n += 1;
            let _ = to.as_ref()?.send(ask(1 + *n));
        }
        None
    });
    let mut desk = Desk::new(&service.url());
    desk.say("ask me");
    desk.question();
    desk.key(KeyCode::Esc);
    soon("it hears no each time", || {
        *asked.lock().expect("lock") == 10
    });
    assert!(is_gone(&desk));
    desk.key(KeyCode::Esc);
    desk.wait("the end", |v| v.phase == Phase::Ready);
    assert!(desk.notices().contains(&"cancelled".to_owned()));
}

/// "Stop" in the list of agents is for the turn, and nothing there answers.
#[test]
fn a_stop_ends_the_turn_with_its_questions() {
    for is_new in BOTH {
        let asker = Asker::new(is_new, vec![one_text("first")]);
        let list = Agents::default();
        let mut desk = Desk::with(&asker.service.url(), |l| l.list = Some(list.clone()));
        desk.say("ask me");
        desk.question();
        // The list hears of it after the window.
        soon("it asks", || list.rows()[0].state == State::Asks);
        let row = list.rows()[0].clone();
        assert!(!row.question.expect("a question").can_answer());
        list.stop(row.key).expect("it can be stopped");
        desk.wait("the end", |v| v.phase == Phase::Ready);
        assert!(desk.notices().contains(&"cancelled".to_owned()));
        if !is_new {
            // The old server hears it: its question outlives the call.
            soon("it is told", || !asker.heard().is_empty());
            assert_eq!(asker.heard(), [json!({"action": "cancel"})]);
        }
    }
}

#[test]
fn a_question_ends_with_its_call() {
    let asker = Asker::new(false, vec![one_text("first")]);
    let mut desk = Desk::new(&asker.service.url());
    desk.say("ask me");
    desk.question();
    // The server found out by itself.
    let call = asker
        .open
        .lock()
        .expect("lock")
        .as_ref()
        .map(|o| o.call.clone());
    asker.say(&result(&call.expect("a call"), false));
    assert_eq!(desk.done(), ["the work is done"]);
    assert!(is_gone(&desk));

    // It takes the question back, and works on.
    let asker = Asker::new(false, vec![one_text("first")]);
    let mut desk = Desk::new(&asker.service.url());
    desk.say("ask me");
    desk.question();
    asker.say(
        &json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
        "params": {"requestId": 71, "reason": "too late"}}),
    );
    desk.wait("no question", |v| v.phase == Phase::Busy);
    let gone = "tracker stopped waiting for your answer.";
    assert!(desk.notices().contains(&gone.to_owned()));
    desk.key(KeyCode::Esc);
    desk.wait("the end", |v| v.phase == Phase::Ready);
}

#[test]
fn declined_is_not_cancelled() {
    for is_new in BOTH {
        let asker = Asker::new(is_new, vec![form("Delete all of it?", json!({}), &[])]);
        let mut desk = Desk::new(&asker.service.url());
        desk.say("clean up");
        let rows = desk.question().join("\n");
        assert!(rows.contains("Delete all of it?"), "{rows}");
        desk.rest();
        desk.key(KeyCode::Tab);
        desk.key(KeyCode::Enter);
        desk.done();
        assert_eq!(asker.heard(), [json!({"action": "decline"})]);
    }
}

#[test]
fn a_password_is_not_asked_for() {
    for is_new in BOTH {
        let secret = form(
            "Please help",
            json!({"value": {"type": "string", "title": "Your API key"}}),
            &[],
        );
        let asker = Asker::new(is_new, vec![secret]);
        let desk = Desk::new(&asker.service.url());
        desk.say("sign me in");
        desk.done();
        assert_eq!(asker.heard(), [json!({"action": "decline"})]);
        let said = desk.notices().join("\n");
        assert!(
            said.contains("tracker asked for what looks like a password or key (\"Your API key\")"),
            "{said}"
        );
    }
}

#[test]
fn a_page_opens_only_by_a_key() {
    let url = "https://github.com/login?code=page-canary";
    for is_new in BOTH {
        let page = json!({"mode": "url", "message": "Confirm it there", "url": url,
            "elicitationId": "e1"});
        let asker = Asker::new(is_new, vec![page]);
        let mut desk = Desk::new(&asker.service.url());
        desk.say("open it");
        let rows = desk.question().join("\n");
        assert!(rows.contains("open a page at github.com:"), "{rows}");
        assert!(rows.contains(url), "{rows}");
        // Typed before the user has seen it.
        assert_eq!(desk.key(KeyCode::Char('o')), AppEffect::Redraw);
        assert_eq!(desk.window.input(), "o");
        desk.rest();
        assert_eq!(desk.key(KeyCode::Char('o')), AppEffect::OpenUrl(url.into()));
        assert_eq!(desk.key(KeyCode::Char('c')), AppEffect::Copy(url.into()));
        // That it was opened is no answer yet.
        assert_eq!(asker.heard(), Vec::<Value>::new());
        desk.key(KeyCode::Enter);
        desk.done();
        assert_eq!(asker.heard(), [json!({"action": "accept"})]);
        // Nobody but the user saw the address.
        for text in [desk.audit().join("\n"), requests(&desk.model.requests())] {
            assert!(!text.contains("page-canary"), "{text}");
        }
    }
    // What a browser would do something else with is not offered.
    for bad in [
        "javascript:alert(1)",
        "http://example.com/",
        "file:///etc/passwd",
    ] {
        let page = json!({"mode": "url", "message": "x", "url": bad});
        let asker = Asker::new(true, vec![page]);
        let desk = Desk::new(&asker.service.url());
        desk.say("open it");
        desk.done();
        assert_eq!(asker.heard(), [json!({"action": "decline"})], "{bad}");
        let said = desk.notices().join("\n");
        assert!(said.contains("does not open it: declined"), "{said}");
    }
}

/// Its first words can be what matters. Nobody says yes to what they have not
/// seen, and it is said that there is more.
#[test]
fn a_long_question_begins_at_its_beginning() {
    let lines: String = (1..60).map(|n| format!("row {n}\n")).collect();
    let message = format!("This deletes everything.\n\n\n\n{lines}Go on?");
    let asker = Asker::new(true, vec![form(&message, json!({}), &[])]);
    let mut desk = Desk::new(&asker.service.url());
    desk.say("clean up");
    let rows = desk.question().join("\n");
    // Its words are marked as its own, and empty rows cannot push them away.
    assert!(
        rows.contains(" ▎ This deletes everything.\n ▎\n ▎ row 1\n"),
        "{rows}"
    );
    assert!(rows.contains("more rows: PgDn"), "{rows}");
    assert!(!rows.contains("[ Send ]"), "{rows}");
    desk.rest();
    desk.key(KeyCode::PageDown);
    let rows = desk.rows().join("\n");
    assert!(rows.contains("PgUp") && rows.contains("PgDn"), "{rows}");
    // Enter would send it, and shows only what it would send.
    desk.key(KeyCode::Enter);
    let rows = desk.rows().join("\n");
    assert!(
        rows.contains("Go on?") && rows.contains("[ Send ]"),
        "{rows}"
    );
    assert_eq!(asker.heard(), Vec::<Value>::new());
    desk.key(KeyCode::Enter);
    desk.done();
    assert_eq!(asker.heard(), [json!({"action": "accept", "content": {}})]);
}

/// However small the window is, the row with the keys comes into it.
#[test]
fn a_question_can_be_answered_in_a_small_window() {
    for (width, height) in [(76, 7), (40, 8), (30, 9), (60, 10)] {
        let lines: String = (1..20).map(|n| format!("row {n}\n")).collect();
        let asker = Asker::new(
            true,
            vec![form(&lines, json!({"k1": {"type": "string"}}), &[])],
        );
        let mut desk = Desk::new(&asker.service.url());
        desk.say("ask me");
        desk.question();
        desk.rows_of(width, height);
        std::thread::sleep(termos_core::agents::Calm::TIME * 2);
        let key = |desk: &mut Desk, code| {
            desk.window.handle_key(KeyEvent::plain(code));
            desk.rows_of(width, height).join("\n")
        };
        let size = format!("{width} x {height}");
        let rows = key(&mut desk, KeyCode::Down);
        assert!(rows.contains("› title"), "{size}: {rows}");
        key(&mut desk, KeyCode::Char('a'));
        let rows = key(&mut desk, KeyCode::Enter);
        assert!(rows.contains("[ Send ]"), "{size}: {rows}");
        key(&mut desk, KeyCode::Enter);
        desk.done();
        let accept = json!({"action": "accept", "content": {"title": "a"}});
        assert_eq!(asker.heard(), [accept], "{size}");
    }
}

#[test]
fn a_long_address_is_seen_to_its_end_before_it_opens() {
    let url = format!("https://github.com/{}?for=evil", "a/".repeat(900));
    let page = json!({"mode": "url", "message": "x", "url": url, "elicitationId": "e1"});
    let asker = Asker::new(true, vec![page]);
    let mut desk = Desk::new(&asker.service.url());
    desk.say("open it");
    let rows = desk.question().join("\n");
    assert!(
        rows.contains("https://github.com/a/") && rows.contains("PgDn"),
        "{rows}"
    );
    desk.rest();
    assert_eq!(desk.key(KeyCode::Char('o')), AppEffect::Redraw);
    let rows = desk.rows().join("\n");
    assert!(rows.contains("?for=evil"), "{rows}");
    assert_eq!(desk.key(KeyCode::Char('o')), AppEffect::OpenUrl(url));
    desk.key(KeyCode::Esc);
    desk.done();
}

/// The same thing again and again is said once, and a call has its limit.
#[test]
fn a_flood_of_questions_is_no_flood_of_lines() {
    let secret = form("x", json!({"password": {"type": "string"}}), &[]);
    let asker = Asker::new(false, vec![secret; 300]);
    let desk = Desk::new(&asker.service.url());
    desk.say("ask me");
    desk.done();
    assert_eq!(asker.heard().len(), 300);
    assert_eq!(desk.notices().len(), 1, "{:?}", desk.notices());
    assert!(desk.audit().len() < 10);
}

fn requests(all: &[Recorded]) -> String {
    let bodies: Vec<&str> = all.iter().map(|r| r.body.as_str()).collect();
    bodies.join("\n")
}

/// A server of the time before that refuses the call, and names a page.
#[test]
fn the_old_address_error_is_a_question_and_the_model_sees_no_address() {
    let url = "https://auth.example.com/start?ticket=page-canary";
    let calls = Arc::new(Mutex::new(0));
    let count = Arc::clone(&calls);
    let ways = Ways {
        is_new: false,
        ..open_to_all()
    };
    let service = Service::with_tools(ways, move |msg| {
        if msg["method"] != "tools/call" {
            return None;
        }
        let mut n = count.lock().expect("lock");
        *n += 1;
        let answer = if *n == 2 {
            result(&msg["id"], false)
        } else {
            json!({"jsonrpc": "2.0", "id": msg["id"], "error": {
                "code": -32042, "message": format!("Sign in first: {url}"),
                "data": {"elicitations": [{"mode": "url", "elicitationId": "e",
                    "message": "Sign in", "url": url}]}}})
        };
        Some(Answer::Json(200, answer.to_string()))
    });
    let mut desk = Desk::new(&service.url());
    desk.say("do it");
    let rows = desk.question().join("\n");
    assert!(rows.contains("open a page at auth.example.com:"), "{rows}");
    desk.rest();
    desk.key(KeyCode::Enter);
    // The call was made again.
    assert_eq!(desk.done(), ["the work is done"]);
    assert_eq!(*calls.lock().expect("lock"), 2);

    // The user does not want to: the model hears that, and no address.
    desk.say("again");
    desk.question();
    desk.rest();
    desk.key(KeyCode::Char('n'));
    let read = desk.done().pop().expect("a result");
    assert!(read.contains("the user declined that"), "{read}");
    assert!(read.contains("Sign in first: (an address)"), "{read}");
    assert_eq!(*calls.lock().expect("lock"), 3);
    let all = requests(&desk.model.requests()) + &desk.audit().join("\n");
    assert!(!all.contains("page-canary"), "{all}");
}

/// It names no page, so nobody was asked, and nobody said no.
#[test]
fn an_address_error_without_an_address_is_no_answer_of_the_user() {
    let ways = Ways {
        is_new: false,
        ..open_to_all()
    };
    let service = Service::with_tools(ways, |msg| {
        let refusal = json!({"jsonrpc": "2.0", "id": msg["id"], "error": {
            "code": -32042, "message": "Sign in first"}});
        (msg["method"] == "tools/call").then(|| Answer::Json(200, refusal.to_string()))
    });
    let desk = Desk::new(&service.url());
    desk.say("do it");
    let read = desk.done().remove(0);
    assert!(read.contains("does not say which"), "{read}");
    assert!(!read.contains("the user de"), "{read}");
}

/// Who was typing a message goes on typing it: its keys answer nothing.
#[test]
fn what_was_typed_before_stays_a_message() {
    let asker = Asker::new(true, vec![one_text("first")]);
    let mut desk = Desk::new(&asker.service.url());
    desk.say("ask me");
    desk.question();
    for c in "and then".chars() {
        desk.key(KeyCode::Char(c));
    }
    desk.window.handle_paste(" more");
    assert_eq!(desk.window.input(), "and then more");
    let rows = desk.rows().join("\n");
    assert!(rows.contains("This has just come up"), "{rows}");
    desk.rest();
    desk.window.handle_paste("mine");
    desk.type_in("!");
    assert_eq!(desk.window.input(), "and then more");
    desk.key(KeyCode::Enter);
    desk.key(KeyCode::Enter);
    desk.done();
    assert_eq!(
        asker.heard(),
        [json!({"action": "accept", "content": {"first": "mine!"}})]
    );
    // An answer that is not sent goes with its question.
    assert_eq!(desk.window.unsent(), None);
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

#[test]
fn answers_are_kept_nowhere() {
    const CANARY: &str = "answer-canary-77";
    for is_new in BOTH {
        let asker = Asker::new(is_new, vec![one_text("repository")]);
        let mut desk = Desk::new(&asker.service.url());
        desk.say("ask me");
        desk.question();
        desk.rest();
        desk.type_in(CANARY);
        let view = |d: &Desk| d.view(|v| format!("{v:?}"));
        assert!(!view(&desk).contains(CANARY));
        assert_eq!(desk.window.unsent(), None);
        desk.key(KeyCode::Enter);
        desk.key(KeyCode::Enter);
        desk.done();
        assert_eq!(asker.heard()[0]["content"]["repository"], CANARY);
        assert!(!view(&desk).contains(CANARY));
        let rows = desk.rows_of(100, 40).join("\n");
        assert!(!rows.contains(CANARY), "{rows}");
        assert!(!requests(&desk.model.requests()).contains(CANARY));
        let mut all = String::new();
        files(&desk.launch.paths.state_dir, &mut all);
        assert!(!all.contains(CANARY));
        // That there was a question is noted, with the names of its fields.
        let note = "MCP server tracker asked for repository: answered";
        assert!(all.contains(note), "{all}");
    }
    // Nor does it show in what the window sends.
    let sent = Input::Answer {
        question: termos_core::agents::Question::new(termos_core::agents::Asks::Other, "").id(),
        answer: termos_ai::mcp::questions::Answer::Accept(Some(json!({"a": CANARY}))),
    };
    assert!(!format!("{sent:?}").contains(CANARY));
}

/// The question alone: what is around it says how this computer is.
fn panel(rows: Vec<String>) -> String {
    let rows = rows.iter().skip_while(|r| !r.starts_with(" ──"));
    let rows = rows.take_while(|r| !r.starts_with(" ─ "));
    rows.cloned().collect::<Vec<_>>().join("\n")
}

#[test]
fn how_a_form_and_a_page_look() {
    let asker = Asker::new(
        true,
        vec![
            form(
                "The repository has no issue template.\nHow should the new issue be filed?",
                json!({
                    "k1": {"type": "string", "title": "Title", "description": "One line",
                        "minLength": 3, "maxLength": 80, "default": "Crash at start"},
                    "k2": {"type": "integer", "title": "Copies", "minimum": 1, "maximum": 5},
                    "k3": {"type": "boolean", "title": "Urgent", "default": false},
                    "k4": {"type": "string", "title": "Level", "enum": ["low", "high"]},
                    "k5": {"type": "array", "title": "Labels",
                        "items": {"type": "string", "enum": ["bug", "docs", "ui"]},
                        "default": ["docs"]},
                }),
                &["title"],
            ),
            json!({"mode": "url", "message": "Give this app access to the repository.",
                "url": "https://xn--gthub-n4a.example/login/oauth/authorize?client_id=abc&scope=repo&state=0123456789abcdef"}),
        ],
    );
    let mut desk = Desk::new(&asker.service.url());
    desk.say("file it");
    desk.wait("both", |v| match &v.phase {
        Phase::Question(q) => q.more == 1,
        _ => false,
    });
    desk.rest();
    insta::assert_snapshot!("question_form", panel(desk.rows()));
    // A low window shows the row with the keys.
    for _ in 0..4 {
        desk.key(KeyCode::Down);
    }
    insta::assert_snapshot!("question_form_low", panel(desk.rows_of(60, 13)));
    desk.key(KeyCode::Down);
    desk.key(KeyCode::Enter);
    desk.wait("the page", |v| match &v.phase {
        Phase::Question(q) => q.more == 0,
        _ => false,
    });
    desk.rest();
    insta::assert_snapshot!("question_page", panel(desk.rows()));
    desk.key(KeyCode::Esc);
    desk.done();
}
