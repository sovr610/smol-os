// SPDX-License-Identifier: GPL-3.0-or-later
//! A real server with a real shell, and the page for browsers on it.

#![allow(dead_code, unreachable_pub)]

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use http::{HeaderMap, StatusCode};
use serde_json::{Value, json};
use termos_core::agents::{Act, Agents, Answer, Asks, Key, Kind, Question, Row, State};
use termos_core::config::{Config, WebConfig};
use termos_core::paths::Paths;
use termos_core::wire::{ConnKind, Hello, Request};
use termos_shell::server::{Connector, Server, ServerOptions};
use termos_web::gate::Listens;
use termos_web::{Desk, Later, Rights, Screen, ToServer, Web};

pub const T: Duration = Duration::from_secs(20);

pub struct TestDesk(Connector, tokio::sync::mpsc::UnboundedSender<String>);

impl Desk for TestDesk {
    fn attach(&self, session: Option<String>, watches: bool) -> Later<'_, Result<Screen, String>> {
        Box::pin(async move {
            let mut hello = Hello::new(ConnKind::Frontend);
            hello.session = session;
            let client = self.0.frontend(hello, watches).await;
            let mut client = client.map_err(|e| e.message)?;
            let none = tokio::sync::mpsc::unbounded_channel().1;
            let rx = std::mem::replace(&mut client.rx, none);
            Ok(Screen {
                session: client.session.clone(),
                rx,
                tell: Box::new(move |t| match t {
                    ToServer::Msg(m) => client.send(m),
                    ToServer::Shown => client.shown(),
                }),
            })
        })
    }

    fn say(&self, text: String) {
        let _ = self.1.send(text);
    }

    fn sessions(&self) -> Later<'_, Vec<(String, String)>> {
        Box::pin(async {
            let all = self.0.control(Request::new(0, "session.list", None)).await;
            let all = all.and_then(|r| r.into_result().ok()).unwrap_or_default();
            let of = |s: &Value, k: &str| s[k].as_str().unwrap_or_default().to_owned();
            let all = all.as_array().cloned().unwrap_or_default();
            all.iter().map(|s| (of(s, "id"), of(s, "name"))).collect()
        })
    }
}

/// What a device that signed in keeps.
pub struct Signed {
    pub cookie: String,
    pub key: String,
}

pub struct Site {
    pub web: Web,
    pub agents: Agents,
    pub connector: Connector,
    pub said: tokio::sync::mpsc::UnboundedReceiver<String>,
    pub port: u16,
    pub home: u16,
    pub http: reqwest::Client,
    _dir: tempfile::TempDir,
}

fn paths(dir: &Path) -> Paths {
    Paths {
        config_dir: dir.join("config"),
        state_dir: dir.join("state"),
        runtime_dir: dir.join("run"),
        data_dir: dir.join("data"),
    }
}

impl Site {
    pub async fn start() -> Self {
        // The listener asks for TLS's provider, as reqwest here does.
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = paths(dir.path());
        let shell = if cfg!(windows) { "cmd.exe" } else { "/bin/sh" };
        let config = format!(
            "shell = \"{shell}\"\n[tutorial]\nshow-on-first-run = false\n[status]\nclock = false\n[ui]\nanimations = false\nstart = \"terminal\"\nsplash = false\n"
        );
        let file = paths.config_file();
        let config = Config::parse(&config, &file).expect("config");
        let agents = Agents::default();
        let mut opts = ServerOptions::new("test", paths.clone(), file);
        opts.env_shell = None;
        opts.agents = agents.clone();
        if cfg!(windows) {
            opts.pane_env = vec![("PROMPT".into(), "$$$S".into())];
        }
        let server = Server::new(opts, config);
        let connector = server.connector();
        tokio::spawn(server.run(None));
        let new = Request::new(1, "session.new", Some(json!({ "name": "main" })));
        connector.control(new).await.expect("answered");
        let web = Web::new(paths.state_dir.join("web"), "test", agents.clone());
        let (tx, said) = tokio::sync::mpsc::unbounded_channel();
        let desk = Arc::new(TestDesk(connector.clone(), tx));
        web.join(desk, tokio::runtime::Handle::current());
        web.apply(&WebConfig {
            enabled: true,
            port: 0,
            home_network: true,
            home_port: 0,
            ..WebConfig::default()
        });
        let v = web.view();
        let (Listens::On(port), Listens::On(home)) = (v.here, v.home) else {
            panic!("nothing listens");
        };
        Self {
            web,
            agents,
            connector,
            said,
            port,
            home,
            http: reqwest::Client::builder()
                .no_proxy()
                .danger_accept_invalid_certs(true)
                .build()
                .expect("client"),
            _dir: dir,
        }
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    pub fn origin(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// Signs a device in.
    pub async fn device(&self, rights: Rights) -> Signed {
        let code = self.web.new_code(rights).expect("code");
        let r = self
            .http
            .post(self.url("/api/sign-in"))
            .header("origin", self.origin())
            .json(&json!({ "code": code.expose() }))
            .send()
            .await
            .expect("sent");
        assert_eq!(r.status(), StatusCode::OK);
        let cookie = cookie(r.headers());
        let body: Value = r.json().await.expect("json");
        let key = body["key"].as_str().expect("a key").to_owned();
        Signed { cookie, key }
    }
}

pub fn cookie(h: &HeaderMap) -> String {
    let all = h.get("set-cookie").expect("cookie").to_str().expect("text");
    assert!(
        all.contains("HttpOnly") && all.contains("SameSite=Strict"),
        "{all}"
    );
    all.split(';').next().expect("value").to_owned()
}

/// An agent that asks for `command`: the question's number, and the answers
/// that come.
pub fn ask(agents: &Agents, command: &str) -> (u64, tokio::sync::mpsc::UnboundedReceiver<Answer>) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let seat = agents.seat_with(move |act| match act {
        Act::Answer(_, a) => tx.send(a).is_ok(),
        Act::Stop(_) => false,
    });
    let q = Question::new(Asks::Permission, command).answerable(None);
    let id = q.id().get();
    let mut row = Row::new(
        Key::fresh(),
        Kind::Cli,
        "claude",
        State::Asks,
        Instant::now(),
    );
    row.question = Some(q);
    seat.set(vec![row]);
    // For as long as the test.
    std::mem::forget(seat);
    (id, rx)
}
