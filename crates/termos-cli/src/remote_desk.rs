// SPDX-License-Identifier: GPL-3.0-or-later
//! Joins the page for browsers (termos-web) to the server (D-184).

use serde_json::{Value, json};
use termos_core::wire::{ConnKind, Hello, Request};
use termos_shell::server::Connector;
use termos_web::{Desk, Later, Screen, ToServer};
use tokio::sync::mpsc;

pub(crate) struct ServerDesk(pub(crate) Connector);

impl ServerDesk {
    async fn ask(&self, method: &str, params: Value) -> Option<Value> {
        let answer = self
            .0
            .control(Request::new(0, method, Some(params)))
            .await?;
        answer.into_result().ok()
    }
}

impl Desk for ServerDesk {
    fn attach(&self, session: Option<String>, watches: bool) -> Later<'_, Result<Screen, String>> {
        Box::pin(async move {
            let mut hello = Hello::new(ConnKind::Frontend);
            hello.session = session;
            let client = self.0.frontend(hello, watches).await;
            let mut client = client.map_err(|e| e.message)?;
            // The page reads here, the client goes when the page does.
            let rx = std::mem::replace(&mut client.rx, mpsc::unbounded_channel().1);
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
        let to = self.0.clone();
        tokio::spawn(async move {
            let params = json!({ "text": text });
            to.control(Request::new(0, "notify.send", Some(params)))
                .await;
        });
    }

    fn sessions(&self) -> Later<'_, Vec<(String, String)>> {
        Box::pin(async move {
            let all = self.ask("session.list", json!({})).await;
            let all = all.and_then(|v| v.as_array().cloned()).unwrap_or_default();
            let of = |s: &Value, k: &str| s[k].as_str().map(str::to_owned);
            let both = |s: &Value| Some((of(s, "id")?, of(s, "name")?));
            all.iter().filter_map(both).collect()
        })
    }
}
