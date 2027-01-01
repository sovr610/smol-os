// SPDX-License-Identifier: GPL-3.0-or-later
//! The page over the network, on a real server with a real shell (D-184):
//! signing in, what each device may do, links, and who is turned away.

mod common;

use std::time::{Duration, Instant};

use common::{Signed, Site, T, ask};
use futures_util::{SinkExt as _, StreamExt as _};
use http::StatusCode;
use serde_json::{Value, json};
use termos_core::agents::Answer;
use termos_core::config::WebConfig;
use termos_core::wire::Request;
use termos_web::Rights;
use tokio::net::TcpStream;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;

/// A page that is open, as its script is.
async fn open(site: &Site, device: Option<&Signed>, link: Option<&str>) -> Page {
    let url = format!("ws://127.0.0.1:{}/live", site.port);
    let mut req = url.into_client_request().expect("request");
    let h = req.headers_mut();
    h.insert("origin", site.origin().parse().expect("origin"));
    if let Some(d) = device {
        h.insert("cookie", d.cookie.parse().expect("cookie"));
    }
    let tcp = TcpStream::connect(("127.0.0.1", site.port)).await;
    let (ws, _) = tokio_tungstenite::client_async(req, tcp.expect("connected"))
        .await
        .expect("upgraded");
    let mut page = Page {
        ws,
        rows: Vec::new(),
        size: (0, 0),
    };
    if let Some(token) = link {
        page.say(json!({ "t": "link", "token": token })).await;
    }
    let key = device.map(|d| d.key.as_str());
    page.say(json!({ "t": "hello", "cols": 90, "rows": 24, "cell": [8, 16], "bg": 0, "key": key }))
        .await;
    page
}

/// A page with the screen it was sent.
struct Page {
    ws: WebSocketStream<TcpStream>,
    rows: Vec<Vec<String>>,
    size: (u64, u64),
}

impl Page {
    async fn say(&mut self, v: Value) {
        let _ = self.ws.send(Message::text(v.to_string())).await;
    }

    async fn type_text(&mut self, text: &str) {
        for c in text.chars() {
            let k = if c == '\n' {
                "Enter".into()
            } else {
                c.to_string()
            };
            self.say(json!({ "t": "key", "k": k })).await;
        }
    }

    /// The next message that is not a frame.
    async fn next(&mut self) -> Option<Value> {
        loop {
            let msg = tokio::time::timeout(T, self.ws.next())
                .await
                .expect("in time");
            let Some(Ok(Message::Text(t))) = msg else {
                match msg {
                    Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Binary(_))) => continue,
                    _ => return None,
                }
            };
            let v: Value = serde_json::from_str(t.as_str()).expect("json");
            if v["t"] != "frame" {
                return Some(v);
            }
            self.take(&v);
            self.say(json!({ "t": "shown" })).await;
        }
    }

    fn take(&mut self, v: &Value) {
        let n = |v: &Value| usize::try_from(v.as_u64().expect("number")).expect("small");
        if v["clear"] == true {
            self.size = (v["c"].as_u64().expect("c"), v["r"].as_u64().expect("r"));
            self.rows = vec![vec![" ".into(); n(&v["c"])]; n(&v["r"])];
        }
        for span in v["s"].as_array().expect("spans") {
            let span = span.as_array().expect("span");
            let (row, mut col) = (n(&span[0]), n(&span[1]));
            for run in span[2..].chunks(2) {
                let cells: Vec<(String, usize)> = match &run[1] {
                    Value::String(s) => s.chars().map(|c| (c.to_string(), 1)).collect(),
                    v => v
                        .as_array()
                        .expect("cells")
                        .iter()
                        .map(|c| (c[0].as_str().expect("text").to_owned(), n(&c[1])))
                        .collect(),
                };
                for (s, w) in cells {
                    self.rows[row][col] = s;
                    col += w;
                }
            }
        }
    }

    fn text(&self) -> String {
        let lines = self.rows.iter().map(|r| r.concat().trim_end().to_owned());
        lines.collect::<Vec<_>>().join("\n")
    }

    async fn until(&mut self, what: &str, pred: impl Fn(&str) -> bool) {
        let end = Instant::now() + T;
        while !pred(&self.text()) {
            assert!(Instant::now() < end, "no {what}:\n{}", self.text());
            let Ok(msg) = tokio::time::timeout(T, self.ws.next()).await else {
                panic!("no {what}:\n{}", self.text());
            };
            if let Some(Ok(Message::Text(t))) = msg {
                let v: Value = serde_json::from_str(t.as_str()).expect("json");
                assert_ne!(v["t"], "bye", "{v}");
                if v["t"] == "frame" {
                    self.take(&v);
                    self.say(json!({ "t": "shown" })).await;
                }
            }
        }
    }

    async fn bye(&mut self) -> String {
        loop {
            let v = self.next().await.expect("a goodbye");
            if v["t"] == "bye" {
                return v["why"].as_str().expect("why").to_owned();
            }
        }
    }
}

#[tokio::test]
async fn nobody_gets_in_without_a_code() {
    let site = Site::start().await;
    // The page is for everybody, and holds nothing.
    let r = site.http.get(site.url("/")).send().await.expect("page");
    assert_eq!(r.status(), StatusCode::OK);
    let policy = r.headers()["content-security-policy"]
        .to_str()
        .expect("text");
    assert!(policy.contains("default-src 'none'") && !policy.contains("unsafe"));
    let me = site.http.get(site.url("/api/me")).send().await.expect("me");
    assert_eq!(
        me.json::<Value>().await.expect("json"),
        json!({ "in": false })
    );
    // Not by another name, which a page elsewhere could have given us.
    let asked = site.http.get(site.url("/"));
    let r = asked
        .header("host", "evil.example")
        .send()
        .await
        .expect("sent");
    assert_eq!(r.status(), StatusCode::MISDIRECTED_REQUEST);
    // Nor with the right code from another page, or from none.
    let code = site.web.new_code(Rights::All).expect("code");
    let try_from = |origin: Option<&str>, code: &str| {
        let mut r = site.http.post(site.url("/api/sign-in"));
        if let Some(o) = origin {
            r = r.header("origin", o);
        }
        r.json(&json!({ "code": code })).send()
    };
    for other in [None, Some("https://evil.example"), Some("null")] {
        let r = try_from(other, code.expose()).await.expect("sent");
        assert_eq!(r.status(), StatusCode::FORBIDDEN, "{other:?}");
    }
    let origin = site.origin();
    let r = try_from(Some(&origin), "2222-2222").await.expect("sent");
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    assert!(r.headers().get("set-cookie").is_none());
    let long = "x".repeat(64 * 1024);
    let r = try_from(Some(&origin), &long).await.expect("sent");
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    // The screen neither.
    assert_eq!(open(&site, None, None).await.bye().await, "sign-in");
    let wrong = Signed {
        cookie: format!("termos-0={}", "A".repeat(43)),
        key: "A".repeat(43),
    };
    assert_eq!(open(&site, Some(&wrong), None).await.bye().await, "sign-in");
    let mut p = open(&site, None, Some("wrong")).await;
    assert_eq!(p.bye().await, "this link is no longer good");
}

#[tokio::test]
async fn a_device_that_may_all_types() {
    let mut site = Site::start().await;
    let c = site.device(Rights::All).await;
    let said = site.said.recv().await.expect("told");
    assert!(said.contains("signed in and may do everything"), "{said}");
    let mut p = open(&site, Some(&c), None).await;
    let hello = p.next().await.expect("hello");
    assert_eq!(
        (&hello["t"], &hello["rights"]),
        (&json!("hello"), &json!("all"))
    );
    p.until("a prompt", |s| {
        s.lines().any(|l| l.trim_end().ends_with(['$', '#']))
    })
    .await;
    assert_eq!(p.size, (90, 24));
    p.type_text("echo from-the-^page\n").await;
    // Windows' shell drops the ^.
    let typed = |s: &str| s.contains("from-the-^page") || s.contains("from-the-page");
    p.until("what was typed", typed).await;
    // Signed out, it is out at once.
    let id = site.web.view().devices[0].0.id;
    assert_eq!(site.web.view().devices[0].1, 1);
    site.web.sign_out(id).expect("signed out");
    assert_eq!(p.bye().await, "signed out");
    assert_eq!(open(&site, Some(&c), None).await.bye().await, "sign-in");
}

#[tokio::test]
async fn who_may_only_look_does_nothing_else() {
    let site = Site::start().await;
    let (secret, mut asked) = ask(&site.agents, "rm -r everything");
    let c = site.device(Rights::Look).await;
    let mut p = open(&site, Some(&c), None).await;
    let hello = p.next().await.expect("hello");
    assert_eq!(hello["rights"], "look");
    p.until("the screen", |s| s.contains("[main]")).await;
    p.type_text("echo nothing-typed\n").await;
    p.say(json!({ "t": "paste", "text": "nothing-pasted\n" }))
        .await;
    p.say(json!({ "t": "answer", "q": secret, "a": "allow" }))
        .await;
    // A new code for it, to what it may do now.
    tokio::time::sleep(Duration::from_millis(700)).await;
    p.say(json!({ "t": "answer", "q": secret, "a": "allow" }))
        .await;
    let read = Request::new(1, "pane.list", None);
    site.connector.control(read).await.expect("answered");
    let text = p.text();
    assert!(!text.contains("nothing-"), "{text}");
    assert!(asked.try_recv().is_err(), "nothing was allowed");
    // The rights change: the page starts again with them, and hears of the
    // agents.
    let id = site.web.view().devices[0].0.id;
    site.web.set_rights(id, Rights::Answer).expect("kept");
    assert_eq!(p.bye().await, "again");
    let mut p = open(&site, Some(&c), None).await;
    assert_eq!(p.next().await.expect("hello")["rights"], "answer");
    let v = p.next().await.expect("agents");
    assert_eq!(v["t"], "agents");
    assert_eq!(v["rows"][0]["q"]["text"], "rm -r everything");
}

#[tokio::test]
async fn a_device_answers_what_it_was_shown() {
    let site = Site::start().await;
    let c = site.device(Rights::Answer).await;
    let (q, mut answers) = ask(&site.agents, "cargo add serde");
    let mut p = open(&site, Some(&c), None).await;
    p.next().await.expect("hello");
    assert_eq!(p.next().await.expect("agents")["rows"][0]["q"]["id"], q);
    let mut answer = async |q: u64, a: &str| {
        p.say(json!({ "t": "answer", "q": q, "a": a })).await;
        loop {
            let v = p.next().await.expect("said");
            if v["t"] == "answered" {
                return v["error"].as_str().map(str::to_owned);
            }
        }
    };
    // At once: nobody has read it yet.
    let error = answer(q, "allow").await.expect("refused");
    assert!(error.contains("too soon"), "{error}");
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(answer(q + 1000, "allow").await.is_some());
    assert!(answer(q, "sudo").await.is_some());
    assert!(answers.try_recv().is_err());
    assert_eq!(answer(q, "allow").await, None);
    assert_eq!(answers.recv().await, Some(Answer::Allow));
    // Once.
    assert!(answer(q, "deny").await.is_some());
    assert!(answers.try_recv().is_err());
}

#[tokio::test]
async fn a_link_shows_one_session_until_it_ends() {
    let site = Site::start().await;
    let link = site.web.new_link("main", T).expect("link");
    let mut p = open(&site, None, Some(link.expose())).await;
    let hello = p.next().await.expect("hello");
    assert_eq!(
        (&hello["session"], &hello["rights"]),
        (&json!("main"), &json!("look"))
    );
    p.until("the screen", |s| s.contains("1 watching")).await;
    p.type_text("echo typed\n").await;
    // The link is no device: nothing of the rest opens with it.
    let r = site
        .http
        .get(site.url("/api/me"))
        .header("cookie", format!("termos-0={}", link.expose()))
        .send()
        .await
        .expect("sent");
    assert_eq!(r.json::<Value>().await.expect("json")["in"], false);
    let v = site.web.view();
    assert_eq!(v.links[0].1, 1);
    site.web.end_link(v.links[0].0.id);
    assert_eq!(p.bye().await, "this link is no longer good");
    assert!(!p.text().contains("echo typed"));
    let mut p = open(&site, None, Some(link.expose())).await;
    assert_eq!(p.bye().await, "this link is no longer good");
}

#[tokio::test]
async fn at_home_it_speaks_tls_with_its_own_certificate() {
    let site = Site::start().await;
    let url = format!("https://localhost:{}", site.home);
    let code = site.web.new_code(Rights::Look).expect("code");
    let r = site
        .http
        .post(format!("{url}/api/sign-in"))
        .header("origin", &url)
        .json(&json!({ "code": code.expose() }))
        .send()
        .await
        .expect("sent");
    assert_eq!(r.status(), StatusCode::OK);
    let cookie = r.headers()["set-cookie"].to_str().expect("text");
    assert!(cookie.ends_with("; Secure"), "{cookie}");
    assert!(site.web.view().fingerprint.is_some());
    // A page that came without TLS could be anybody's.
    let code = site.web.new_code(Rights::Look).expect("code");
    let plain = site
        .http
        .post(format!("{url}/api/sign-in"))
        .header("origin", url.replace("https", "http"))
        .json(&json!({ "code": code.expose() }))
        .send();
    assert_eq!(plain.await.expect("sent").status(), StatusCode::FORBIDDEN);
    // Without TLS there is nothing.
    let plain = format!("http://127.0.0.1:{}/", site.home);
    assert!(site.http.get(plain).send().await.is_err());
    // Switched off, nobody listens, and who was there is out.
    let c = site.device(Rights::Look).await;
    let mut p = open(&site, Some(&c), None).await;
    p.next().await.expect("hello");
    site.web.apply(&WebConfig::default());
    assert_eq!(p.bye().await, "remote access was switched off");
    assert!(site.http.get(site.url("/")).send().await.is_err());
}

#[tokio::test]
async fn notifications_go_to_browser_makers_only() {
    let site = Site::start().await;
    let look = site.device(Rights::Look).await;
    let may = site.device(Rights::Answer).await;
    let key = "B".to_owned() + &"A".repeat(86);
    let ask = |d: &Signed, endpoint: &str| {
        site.http
            .post(site.url("/api/alerts"))
            .header("origin", site.origin())
            .header("cookie", &d.cookie)
            .header("x-termos-key", &d.key)
            .json(&json!({ "endpoint": endpoint, "p256dh": key, "auth": "AAAAAAAAAAAAAAAAAAAAAA" }))
            .send()
    };
    let good = "https://web.push.apple.com/x";
    let status = async |d: &Signed, e: &str| ask(d, e).await.expect("sent").status();
    assert_eq!(status(&look, good).await, StatusCode::FORBIDDEN);
    // Nor for who has only the cookie, which a browser takes to other ports.
    let half = Signed {
        cookie: may.cookie.clone(),
        key: String::new(),
    };
    assert_eq!(status(&half, good).await, StatusCode::UNAUTHORIZED);
    assert_eq!(
        status(&may, "https://127.0.0.1/").await,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(status(&may, good).await, StatusCode::OK);
    let told = site.web.view().devices;
    assert_eq!(told.iter().filter(|(d, _)| d.push.is_some()).count(), 1);
}

/// A browser takes a cookie to every port of a computer, so who serves a page
/// on another one gets it. That is not enough.
#[tokio::test]
async fn a_cookie_alone_opens_nothing() {
    let site = Site::start().await;
    let d = site.device(Rights::All).await;
    let me = async |key: Option<&str>| {
        let mut r = site
            .http
            .get(site.url("/api/me"))
            .header("cookie", &d.cookie);
        if let Some(k) = key {
            r = r.header("x-termos-key", k);
        }
        let v: Value = r.send().await.expect("sent").json().await.expect("json");
        v["in"] == true
    };
    assert!(!me(None).await && !me(Some("")).await && !me(Some("x")).await);
    assert!(me(Some(&d.key)).await);
    let half = Signed {
        cookie: d.cookie.clone(),
        key: "x".into(),
    };
    assert_eq!(open(&site, Some(&half), None).await.bye().await, "sign-in");
}

/// Two questions: what comes right after an answer was meant for the first
/// one, whose place the second has taken.
#[tokio::test]
async fn a_double_tap_answers_once() {
    let site = Site::start().await;
    let d = site.device(Rights::Answer).await;
    let (one, mut first) = ask(&site.agents, "ls");
    let (two, mut second) = ask(&site.agents, "rm -r everything");
    let mut p = open(&site, Some(&d), None).await;
    p.next().await.expect("hello");
    p.next().await.expect("agents");
    tokio::time::sleep(Duration::from_millis(600)).await;
    for q in [one, two] {
        p.say(json!({ "t": "answer", "q": q, "a": "allow" })).await;
    }
    assert_eq!(first.recv().await, Some(Answer::Allow));
    let error = loop {
        let v = p.next().await.expect("said");
        if v["t"] == "answered" && v["q"] == two {
            break v["error"].as_str().map(str::to_owned);
        }
    };
    assert!(error.expect("refused").contains("too soon"));
    assert!(second.try_recv().is_err());
    tokio::time::sleep(Duration::from_millis(600)).await;
    p.say(json!({ "t": "answer", "q": two, "a": "deny" })).await;
    assert_eq!(second.recv().await, Some(Answer::Deny));
}

/// Somebody at home who opens connections and says nothing keeps neither the
/// others there out nor who comes another way, and a page that says nothing
/// useful does not keep the server busy.
#[tokio::test]
async fn nobody_keeps_the_others_out() {
    let site = Site::start().await;
    let mut held = Vec::new();
    for _ in 0..40 {
        held.push(
            TcpStream::connect(("127.0.0.1", site.home))
                .await
                .expect("connected"),
        );
    }
    let r = site.http.get(site.url("/")).send().await.expect("here");
    assert_eq!(r.status(), StatusCode::OK);
    drop(held);

    let d = site.device(Rights::Look).await;
    let mut p = open(&site, Some(&d), None).await;
    p.next().await.expect("hello");
    p.until("the screen", |s| s.contains("[main]")).await;
    for _ in 0..20_000 {
        p.ws.feed(Message::text(r#"{"t":"shown"}"#))
            .await
            .expect("sent");
    }
    p.ws.flush().await.expect("sent");
    let start = Instant::now();
    let asked = Request::new(1, "session.list", None);
    site.connector.control(asked).await.expect("answered");
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "{:?}",
        start.elapsed()
    );
    // Nor does it say as much as one that may type.
    let long = json!({ "t": "paste", "text": "x".repeat(8 * 1024) });
    p.say(long).await;
    // The end, with a word or without.
    while p.next().await.is_some_and(|v| v["t"] != "bye") {}
}

/// A link is for the session it was made for, not for its name.
#[tokio::test]
async fn a_link_does_not_go_to_the_next_session_of_that_name() {
    let site = Site::start().await;
    let ask = async |method: &str, params: Value| {
        let r = Request::new(1, method, Some(params));
        site.connector.control(r).await.expect("answered")
    };
    let link = site.web.new_link("main", T).expect("link");
    let mut p = open(&site, None, Some(link.expose())).await;
    p.next().await.expect("hello");
    ask("session.new", json!({ "name": "other" })).await;
    ask("session.kill", json!({ "session": "main" })).await;
    p.bye().await;
    ask("session.new", json!({ "name": "main" })).await;
    let why = open(&site, None, Some(link.expose())).await.bye().await;
    assert!(why.contains("no session"), "{why}");
}

/// What a way in is closed for ends who came in by it.
#[tokio::test]
async fn closing_the_home_network_ends_open_pages() {
    let site = Site::start().await;
    let d = site.device(Rights::Look).await;
    let mut p = open(&site, Some(&d), None).await;
    p.next().await.expect("hello");
    site.web.apply(&WebConfig {
        enabled: true,
        port: 0,
        ..WebConfig::default()
    });
    assert_eq!(p.bye().await, "again");
    let url = format!("https://localhost:{}/", site.home);
    assert!(site.http.get(url).send().await.is_err());
}
