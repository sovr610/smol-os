// SPDX-License-Identifier: GPL-3.0-or-later
//! An agent's window with its session, whose model calls one tool of an MCP
//! server and then says that it is done.

use std::sync::Arc;
use std::time::Duration;

use ratatui_core::{buffer::Buffer, layout::Rect};
use secrecy::SecretString;
use serde_json::{Value, json};
use termos_ai::agent::{self, Input, Item, Launch, Phase};
use termos_ai::mcp::oauth;
use termos_ai::mcp::tokens::SignIns;
use termos_ai::secrets::{Backend, SecretStore};
use termos_ai::ui::AgentWindow;
use termos_core::agents::Calm;
use termos_core::app::{App as _, AppEffect};
use termos_core::config::agents::{McpServerConfig, ProfileConfig, ProviderKind, Rule, ToolRules};
use termos_core::input::{KeyCode, KeyEvent};
use tokio::sync::mpsc;

use super::MockServer;
use super::long::{Chat, Step, all_messages, launch, wait_until};
use super::service::{get, sign_in_at};

pub struct Desk {
    pub window: AgentWindow,
    pub handle: agent::Handle,
    pub model: MockServer,
    pub launch: Launch,
    pub dir: tempfile::TempDir,
}

/// The first tool of a server, and with it the words of the model.
fn first_tool(body: &Value) -> Option<String> {
    let tools = body["tools"].as_array()?;
    let mut names = tools.iter().filter_map(|t| t["function"]["name"].as_str());
    names.find(|n| n.starts_with("mcp__")).map(str::to_owned)
}

/// Calls that tool once for each thing the user says, and then says "Done.".
fn model() -> MockServer {
    let mut chat = Chat::new(200_000, |_| Step::Say("Done."));
    chat.by_body.push(Box::new(|body| {
        let last = all_messages(body).last()?;
        let name = first_tool(body)?;
        // The stand-in takes fixed names.
        let name: &'static str = Box::leak(name.into_boxed_str());
        (last["role"] == "user").then(|| Step::Call(vec![(name, json!({}))]))
    }));
    chat.start().0
}

/// What `termos mcp login` does, in another process, with a browser at hand.
/// Its page, and the code in it, are given back.
pub fn sign_in(desk: &Desk, url: &str) -> String {
    let paths = &desk.launch.paths;
    let file = termos_ai::secrets::file_path(&paths.data_dir);
    let store = SecretStore::with_backend(Backend::File, file).with_work_factor(2);
    store
        .unlock(SecretString::from("pass".to_owned()))
        .expect("unlock");
    let sign_ins = SignIns::new(&paths.state_dir, Arc::new(store));
    let cfg = McpServerConfig {
        url: Some(url.to_owned()),
        ..McpServerConfig::default()
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let earlier = sign_ins.load_any("tracker").expect("read");
    let (entry, back) = rt.block_on(async {
        let waiting = oauth::begin("tracker", &cfg, None, earlier).await;
        let waiting = waiting.expect("a page");
        let page = waiting.page().url.clone();
        let (_keep, mut pasted) = mpsc::channel(1);
        let browser = async {
            let back = sign_in_at(&page).await;
            get(&back).await;
            back
        };
        tokio::join!(waiting.finish(&mut pasted, |_| {}), browser)
    });
    sign_ins
        .keep("tracker", &entry.expect("signed in"))
        .expect("kept");
    back
}

impl Desk {
    /// With the server at `url`, whose tools need no asking.
    pub fn new(url: &str) -> Self {
        Self::with(url, |_| {})
    }

    pub fn with(url: &str, change: impl FnOnce(&mut Launch)) -> Self {
        Self::of(model(), Some(url), change)
    }

    /// With this model, and the server at `url` if there is one.
    pub fn of(model: MockServer, url: Option<&str>, change: impl FnOnce(&mut Launch)) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("project")).expect("a project");
        let mut l = launch(dir.path(), &model.base, ProviderKind::OpenaiCompatible);
        let mut mcp_servers = Vec::new();
        if let Some(url) = url {
            let tracker = McpServerConfig {
                url: Some(url.to_owned()),
                ..McpServerConfig::default()
            };
            l.agents.mcp.insert("tracker".into(), tracker);
            mcp_servers.push("tracker".into());
        }
        l.agents.profiles.insert(
            "default".into(),
            ProfileConfig {
                mcp_servers,
                tools: ToolRules {
                    mcp: Rule::Allow,
                    ..ToolRules::default()
                },
                ..ProfileConfig::default()
            },
        );
        change(&mut l);
        let handle = agent::start(l.clone()).expect("a session");
        let window = AgentWindow::attach(handle.clone());
        let desk = Self {
            window,
            handle,
            model,
            launch: l,
            dir,
        };
        desk.wait("a prompt", |v| v.phase == Phase::Ready);
        desk
    }

    pub fn wait(&self, what: &str, f: impl Fn(&agent::View) -> bool) {
        wait_until(&self.handle, what, f);
    }

    pub fn view<T>(&self, f: impl FnOnce(&agent::View) -> T) -> T {
        f(&self.handle.view.lock().expect("view"))
    }

    pub fn phase(&self) -> Phase {
        self.view(|v| v.phase.clone())
    }

    /// Sends it, and waits until its turn has begun.
    pub fn say(&self, text: &str) {
        let said = |v: &agent::View| {
            let of_user = |i: &&Item| matches!(i, Item::User(_));
            v.items.iter().filter(of_user).count()
        };
        let before = self.view(said);
        self.handle.send(Input::Send(text.into()));
        self.wait("the turn", |v| said(v) > before);
    }

    /// Waits until the turn is over, and gives what the model read of its
    /// calls.
    pub fn done(&self) -> Vec<String> {
        self.wait("the end of the turn", |v| {
            let said = v.items.iter().rev().find_map(|i| match i {
                Item::Assistant { text, done: true } => Some(text.as_str()),
                Item::User(_) => Some(""),
                _ => None,
            });
            v.phase == Phase::Ready && said == Some("Done.")
        });
        self.results()
    }

    pub fn results(&self) -> Vec<String> {
        let asked = self.model.requests();
        let last = asked.iter().rfind(|r| r.path.ends_with("completions"));
        let body = last.expect("a request").json();
        let results = all_messages(&body).iter().filter(|m| m["role"] == "tool");
        results
            .map(|m| m["content"].as_str().unwrap_or_default().to_owned())
            .collect()
    }

    /// Waits for a question of the server, and draws it.
    pub fn question(&mut self) -> Vec<String> {
        self.wait("a question", |v| matches!(v.phase, Phase::Question(_)));
        self.rows()
    }

    pub fn rows(&mut self) -> Vec<String> {
        self.rows_of(76, 24)
    }

    pub fn rows_of(&mut self, width: u16, height: u16) -> Vec<String> {
        let area = Rect::new(0, 0, width, height);
        let mut buf = Buffer::empty(area);
        self.window
            .render(area, &mut buf, &termos_render::theme::Theme::default());
        let cells: Vec<&str> = buf.content().iter().map(|c| c.symbol()).collect();
        let rows = cells.chunks(usize::from(width));
        rows.map(|r| r.concat().trim_end().to_owned()).collect()
    }

    /// The user has seen what is there, and typed nothing for a moment.
    pub fn rest(&mut self) {
        self.rows();
        std::thread::sleep(Calm::TIME + Duration::from_millis(20));
    }

    pub fn key(&mut self, code: KeyCode) -> AppEffect {
        let effect = self.window.handle_key(KeyEvent::plain(code));
        self.rows();
        effect
    }

    pub fn type_in(&mut self, text: &str) {
        for c in text.chars() {
            self.key(KeyCode::Char(c));
        }
    }

    pub fn notices(&self) -> Vec<String> {
        super::long::notices(&self.handle)
    }

    /// The lines of the audit log.
    pub fn audit(&self) -> Vec<String> {
        let id = self.view(|v| v.session_id.clone());
        let log = termos_ai::audit::dir(&self.launch.paths.state_dir).join(format!("{id}.jsonl"));
        let text = std::fs::read_to_string(log).expect("a log");
        text.lines().map(str::to_owned).collect()
    }
}

/// A shared counter for what a stand-in was asked.
pub type Shared<T> = Arc<std::sync::Mutex<T>>;
