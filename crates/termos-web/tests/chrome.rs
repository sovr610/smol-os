// SPDX-License-Identifier: GPL-3.0-or-later
//! The page in a real browser (D-184): Chrome, driven over its own protocol.
//! What only the page's script does is tested here: signing in from the
//! picture's address, typing, and Allow only for what was read to its end.
//!
//! Without a Chrome it is skipped; `TERMOS_REQUIRE_CHROME=1` (CI) makes that
//! a failure, and `TERMOS_CHROME` names one.

mod common;

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use common::{Site, T, ask};
use futures_util::{SinkExt as _, StreamExt as _};
use serde_json::{Value, json};
use termos_core::agents::Answer;
use termos_core::wire::Request;
use termos_web::Rights;
use tokio::net::TcpStream;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;

fn chrome() -> Option<PathBuf> {
    let named = std::env::var_os("TERMOS_CHROME").map(PathBuf::from);
    let names = ["google-chrome", "chromium", "chromium-browser", "chrome"];
    let path = std::env::var_os("PATH").unwrap_or_default();
    let on_path = || {
        let dirs: Vec<PathBuf> = std::env::split_paths(&path).collect();
        let all = names
            .iter()
            .flat_map(|n| dirs.iter().map(move |d| d.join(n)));
        all.into_iter().find(|p| p.is_file())
    };
    let found = named.or_else(on_path);
    let must = std::env::var_os("TERMOS_REQUIRE_CHROME").is_some();
    assert!(found.is_some() || !must, "Chrome must be installed here");
    if found.is_none() {
        eprintln!("skipped: no Chrome here");
    }
    found
}

/// A tab, as Chrome's protocol shows it.
struct Tab {
    ws: WebSocketStream<TcpStream>,
    next: u64,
    chrome: Child,
    _dir: tempfile::TempDir,
}

impl Drop for Tab {
    fn drop(&mut self) {
        let _ = self.chrome.kill();
        let _ = self.chrome.wait();
    }
}

impl Tab {
    async fn open(chrome: PathBuf, url: &str) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let chrome = Command::new(chrome)
            .args(["--headless=new", "--no-sandbox", "--disable-gpu"])
            .args([
                "--no-first-run",
                "--disable-background-networking",
                "--disable-component-update",
            ])
            .args(["--remote-debugging-port=0", "--window-size=420,860"])
            .arg(format!("--user-data-dir={}", dir.path().display()))
            .arg(url)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("Chrome starts");
        let end = Instant::now() + T;
        let pause = || tokio::time::sleep(Duration::from_millis(50));
        let port: u16 = loop {
            let said = std::fs::read_to_string(dir.path().join("DevToolsActivePort"));
            let said = said.ok().and_then(|s| s.lines().next()?.parse().ok());
            if let Some(port) = said {
                break port;
            }
            assert!(Instant::now() < end, "Chrome does not listen");
            pause().await;
        };
        let http = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("client");
        let at = loop {
            let tabs = http
                .get(format!("http://127.0.0.1:{port}/json"))
                .send()
                .await;
            let tabs: Value = match tabs {
                Ok(t) => t.json().await.expect("json"),
                Err(_) => Value::Null,
            };
            let all = tabs.as_array().cloned().unwrap_or_default();
            let page = all.iter().find(|t| t["type"] == "page");
            if let Some(at) = page.and_then(|t| t["webSocketDebuggerUrl"].as_str()) {
                break at.to_owned();
            }
            assert!(Instant::now() < end, "no tab");
            pause().await;
        };
        let tcp = TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("connected");
        let req = at.into_client_request().expect("request");
        let (ws, _) = tokio_tungstenite::client_async(req, tcp)
            .await
            .expect("joined");
        Self {
            ws,
            next: 0,
            chrome,
            _dir: dir,
        }
    }

    async fn call(&mut self, method: &str, params: Value) -> Value {
        self.next += 1;
        let id = self.next;
        let msg = json!({ "id": id, "method": method, "params": params }).to_string();
        self.ws.send(Message::text(msg)).await.expect("sent");
        loop {
            let msg = tokio::time::timeout(T, self.ws.next()).await;
            let msg = msg.expect("in time").expect("open").expect("good");
            let Message::Text(t) = msg else { continue };
            let v: Value = serde_json::from_str(t.as_str()).expect("json");
            if v["id"] == id {
                assert!(v.get("error").is_none(), "{method}: {v}");
                return v["result"].clone();
            }
        }
    }

    /// What `script` comes to on the page.
    async fn eval(&mut self, script: &str) -> Value {
        let params = json!({ "expression": script, "returnByValue": true });
        let v = self.call("Runtime.evaluate", params).await;
        assert!(v.get("exceptionDetails").is_none(), "{script}: {v}");
        v["result"]["value"].clone()
    }

    async fn until(&mut self, what: &str, script: &str) {
        let end = Instant::now() + T;
        // The page may not be there yet.
        let script =
            format!("(() => {{ try {{ return {script}; }} catch {{ return false; }} }})()");
        while self.eval(&script).await != true {
            assert!(Instant::now() < end, "no {what}: {script}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

const CHOICES: &str = "[...document.querySelectorAll('.choices button')].map((b) => b.textContent + !b.disabled).join()";

#[tokio::test]
async fn the_page_works_in_a_browser() {
    let Some(chrome) = chrome() else { return };
    let site = Site::start().await;
    let code = site.web.new_code(Rights::All).expect("code");
    let url = format!("http://localhost:{}/#code={}", site.port, code.expose());
    let mut tab = Tab::open(chrome, &url).await;

    // The picture's address signs in, and does not keep the code.
    tab.until("sign-in", "!document.getElementById('desk').hidden")
        .await;
    assert_eq!(tab.eval("location.hash").await, "");
    tab.until(
        "the screen",
        "document.getElementById('canvas').width > 300",
    )
    .await;
    tab.until(
        "the right to type",
        "!document.getElementById('keys').hidden",
    )
    .await;
    // What is typed gets to the shell.
    tab.eval("document.getElementById('keys').focus()").await;
    let text = json!({ "text": "echo from-chrome-$((40+2))" });
    tab.call("Input.insertText", text).await;
    for kind in ["rawKeyDown", "keyUp"] {
        let key =
            json!({ "type": kind, "key": "Enter", "code": "Enter", "windowsVirtualKeyCode": 13 });
        tab.call("Input.dispatchKeyEvent", key).await;
    }
    let end = Instant::now() + T;
    loop {
        let panes = Request::new(1, "pane.list", None);
        let panes = site.connector.control(panes).await.expect("answered");
        let panes = panes.into_result().expect("panes");
        let read = Request::new(2, "pane.read", Some(json!({ "pane": panes[0]["id"] })));
        let read = site.connector.control(read).await.expect("answered");
        let read = read.into_result().expect("text").to_string();
        let done = if cfg!(windows) {
            "from-chrome-$"
        } else {
            "from-chrome-42"
        };
        if read.contains(done) {
            break;
        }
        assert!(Instant::now() < end, "{read}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // An agent asks, at length, with something that looks like markup.
    let lines: Vec<String> = (0..80).map(|i| format!("echo {i}")).collect();
    let bad = "<img src=x onerror=\"document.title='run'\">";
    let (_, mut answers) = ask(&site.agents, &format!("{bad}\n{}", lines.join("\n")));
    tab.until(
        "the mark",
        "document.getElementById('asking').textContent === '1'",
    )
    .await;
    tab.eval("document.getElementById('tab-agents').click()")
        .await;
    assert_eq!(tab.eval(CHOICES).await, "Denyfalse,Allowfalse");
    tab.until("time to read", "!document.querySelector('.deny').disabled")
        .await;
    // Not before all of it was there.
    assert_eq!(tab.eval(CHOICES).await, "Denytrue,Allowfalse");
    tab.eval("document.querySelector('.allow').click()").await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(answers.try_recv().is_err());
    assert_eq!(
        tab.eval("document.querySelectorAll('#cards img').length")
            .await,
        0
    );
    assert_ne!(tab.eval("document.title").await, "run");
    tab.eval("document.querySelector('.asks').scrollTo(0, 1e6)")
        .await;
    tab.until("Allow", "!document.querySelector('.allow').disabled")
        .await;
    // Another one waits below it: a second tap must not get there.
    let (_, mut others) = ask(&site.agents, "rm -r everything");
    tab.until("both", "document.querySelectorAll('.choices').length === 2")
        .await;
    tab.until("time to read", "!document.querySelector('.allow').disabled")
        .await;
    let both = "document.querySelector('.allow').click(); \
         [...document.querySelectorAll('.choices button')].every((b) => b.disabled)";
    assert_eq!(tab.eval(both).await, true);
    let answer = tokio::time::timeout(T, answers.recv()).await;
    assert_eq!(answer.expect("in time"), Some(Answer::Allow));
    tab.eval("document.querySelectorAll('.allow').forEach((b) => b.click())")
        .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(others.try_recv().is_err());

    // Signed out, the door is there again.
    let id = site.web.view().devices[0].0.id;
    site.web.sign_out(id).expect("signed out");
    tab.until("the door", "!document.getElementById('door').hidden")
        .await;
}
