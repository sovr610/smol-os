// SPDX-License-Identifier: GPL-3.0-or-later
//! MCP servers' tools for agents (ARCHITECTURE.md §11, D-063).
//!
//! A profile lists the servers it may use (`mcp-servers`); only those are
//! started, when a session starts, and stopped with it. A server with a
//! `command` runs as a child speaking MCP over stdio, inside the same
//! sandbox as commands (network only if `network = true`); one with a
//! `url` is reached over streamable HTTP, with a bearer token from the
//! secret store. Its tools reach the model as `mcp__<server>__<tool>`,
//! and every call goes through the permission engine.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex};

use rmcp::RoleClient;
use rmcp::model::{
    CallToolRequestParams, ClientCapabilities, ClientConfig, ContentBlock, Implementation,
    ProtocolVersion,
};
use rmcp::service::{ClientLifecycleMode, ClientServiceExt as _, RunningService};
use secrecy::{ExposeSecret, SecretString};
use serde_json::Value;
use termos_core::config::agents::{McpServerConfig, SandboxMode};

use crate::provider::ToolSpec;
use crate::sandbox::{self, Capabilities, Spec};

type Client = RunningService<RoleClient, ClientConfig>;

/// Prefix of MCP tool names as the model sees them.
pub const PREFIX: &str = "mcp__";

/// The connected servers of one session.
#[derive(Default)]
pub struct Hub {
    servers: BTreeMap<String, Arc<Client>>,
    tools: Vec<(String, String, ToolSpec)>,
    /// Servers that did not start, and why.
    pub problems: Vec<String>,
}

impl std::fmt::Debug for Hub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Hub")
            .field("servers", &self.servers.keys().collect::<Vec<_>>())
            .field("tools", &self.tools.len())
            .finish()
    }
}

/// How to start a local server.
pub struct Launch<'a> {
    pub caps: &'a Capabilities,
    pub mode: SandboxMode,
    pub helper: Option<&'a Path>,
    pub workspace: &'a Path,
    pub hidden: &'a [std::path::PathBuf],
}

impl Hub {
    /// Starts each named server; one that fails is reported in
    /// [`Hub::problems`] and left out.
    pub async fn start(
        names: &[String],
        configs: &BTreeMap<String, McpServerConfig>,
        keys: &BTreeMap<String, SecretString>,
        launch: &Launch<'_>,
    ) -> Self {
        let mut hub = Self::default();
        for name in names {
            let Some(cfg) = configs.get(name) else {
                hub.problems.push(format!(
                    "MCP server {name} is not configured under [agents.mcp]"
                ));
                continue;
            };
            let started = match (&cfg.url, cfg.command.is_empty()) {
                (Some(url), true) => {
                    let start = |how| connect_http(url, cfg, keys.get(name), how);
                    connect(url, start).await
                }
                (None, false) => {
                    let start = |how| spawn_stdio(cfg, launch, how);
                    connect(&cfg.command.join("\0"), start).await
                }
                (Some(_), false) => Err("give either `command` or `url`, not both".into()),
                (None, true) => Err("needs a `command` or a `url`".into()),
            };
            match started {
                Ok(client) => {
                    if let Err(e) = hub.add(name, client).await {
                        hub.problems.push(format!("MCP server {name}: {e}"));
                    }
                }
                Err(e) => hub.problems.push(format!("MCP server {name}: {e}")),
            }
        }
        hub
    }

    /// Adds a connected server, listing its tools.
    pub async fn add(&mut self, name: &str, client: Client) -> Result<(), String> {
        let tools = client.list_all_tools().await.map_err(|e| e.to_string())?;
        for t in tools {
            let full = format!("{PREFIX}{name}__{}", t.name);
            let schema = Value::Object((*t.input_schema).clone());
            self.tools.push((
                name.to_owned(),
                t.name.to_string(),
                ToolSpec {
                    name: full,
                    description: format!(
                        "[MCP server {name}] {}",
                        t.description.as_deref().unwrap_or("(no description)")
                    ),
                    schema,
                },
            ));
        }
        self.servers.insert(name.to_owned(), Arc::new(client));
        Ok(())
    }

    /// The tools to offer the model.
    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools.iter().map(|(_, _, s)| s.clone()).collect()
    }

    /// One that knows a tool, and no server to call.
    #[cfg(test)]
    pub(crate) fn with_tool(server: &str, tool: &str) -> Self {
        let spec = ToolSpec {
            name: format!("{PREFIX}{server}__{tool}"),
            description: String::new(),
            schema: serde_json::json!({}),
        };
        Self {
            tools: vec![(server.to_owned(), tool.to_owned(), spec)],
            ..Self::default()
        }
    }

    /// Server and tool behind a model-facing name.
    pub fn lookup(&self, full: &str) -> Option<(&str, &str)> {
        self.tools
            .iter()
            .find(|(_, _, s)| s.name == full)
            .map(|(server, tool, _)| (server.as_str(), tool.as_str()))
    }

    /// Calls a tool; the text of its result, and whether it failed.
    pub async fn call(&self, server: &str, tool: &str, args: &Value) -> (String, bool) {
        let Some(client) = self.servers.get(server) else {
            return (format!("MCP server {server} is not connected"), true);
        };
        let mut params = CallToolRequestParams::new(tool.to_owned());
        params.arguments = args.as_object().cloned();
        match client.call_tool(params).await {
            Ok(result) => {
                let text = result
                    .content
                    .iter()
                    .map(|c| match c {
                        ContentBlock::Text(t) => t.text.clone(),
                        ContentBlock::Image(_) => "[an image]".into(),
                        ContentBlock::Audio(_) => "[audio]".into(),
                        ContentBlock::Resource(_) => "[an embedded resource]".into(),
                        ContentBlock::ResourceLink(r) => format!("[resource {}]", r.uri),
                        _ => "[content]".into(),
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                let text = match (text.is_empty(), &result.structured_content) {
                    (true, Some(v)) => v.to_string(),
                    _ => text,
                };
                (text, result.is_error.unwrap_or(false))
            }
            Err(e) => (format!("MCP error: {e}"), true),
        }
    }

    /// Stops every server.
    pub async fn shutdown(self) {
        for (_, client) in self.servers {
            if let Ok(client) = Arc::try_unwrap(client) {
                let _ = client.cancel().await;
            }
        }
    }
}

/// Servers that spoke only an older version of MCP: they are asked in that
/// first the next time, until TermOS ends.
static OLDER: LazyLock<Mutex<BTreeSet<String>>> = LazyLock::new(Mutex::default);

/// Connects to the server `key`, which `start` starts anew each time.
///
/// Since 2026-07-28 MCP has no opening. An older server says so when it is
/// asked in the new way, or says nothing for ten seconds, and is then opened
/// as before on the same connection. Some end instead, or answer too late:
/// those are started once more and opened as before.
async fn connect<F: Future<Output = Result<Client, String>>>(
    key: &str,
    start: impl Fn(ClientLifecycleMode) -> F,
) -> Result<Client, String> {
    let newest = ClientLifecycleMode::Auto {
        preferred_versions: vec![ProtocolVersion::V_2026_07_28],
        legacy_version: Some(ProtocolVersion::LATEST_WITH_INITIALIZE),
    };
    let is_older = OLDER.lock().is_ok_and(|o| o.contains(key));
    let (first, second) = if is_older {
        (ClientLifecycleMode::Initialize, newest)
    } else {
        (newest, ClientLifecycleMode::Initialize)
    };
    let client = match start(first).await {
        Ok(client) => client,
        Err(_) => {
            tracing::debug!("an MCP server is started once more, for another version of MCP");
            start(second).await?
        }
    };
    let version = client.peer_info().map(|i| i.protocol_version.clone());
    if let (Some(version), Ok(mut older)) = (version, OLDER.lock()) {
        if version.has_initialize() {
            older.insert(key.to_owned());
        } else {
            older.remove(key);
        }
    }
    Ok(client)
}

/// How TermOS introduces itself: a server that is opened is asked for the
/// newest version that has an opening.
fn introduction() -> ClientConfig {
    let termos = Implementation::new("termos", env!("CARGO_PKG_VERSION"));
    ClientConfig::new(ClientCapabilities::default(), termos)
        .with_protocol_version(ProtocolVersion::LATEST_WITH_INITIALIZE)
}

async fn spawn_stdio(
    cfg: &McpServerConfig,
    launch: &Launch<'_>,
    how: ClientLifecycleMode,
) -> Result<Client, String> {
    let spec = Spec {
        workspace: launch.workspace.to_owned(),
        writable: cfg.write_paths.clone(),
        readable: Vec::new(),
        hidden: launch.hidden.to_vec(),
        // A database's may be what the user set this server up for.
        hide_sockets: false,
        network: sandbox::Network::full(cfg.network),
        cwd: launch.workspace.to_owned(),
        keep_env: false,
        git_writable: false,
    };
    let argv = sandbox::wrap(&spec, launch.caps, launch.mode, launch.helper, &cfg.command)
        .map_err(|e| e.to_string())?;
    let mut cmd = tokio::process::Command::new(&argv[0]);
    cmd.args(&argv[1..]).current_dir(launch.workspace);
    for k in sandbox::secret_env_names(std::env::vars()) {
        cmd.env_remove(k);
    }
    for (k, v) in &cfg.env {
        cmd.env(k, v);
    }
    let (transport, stderr) = rmcp::transport::TokioChildProcess::builder(cmd)
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot start {}: {e}", cfg.command[0]))?;
    // Read for as long as it runs, so it never waits for a full pipe; the
    // last lines say why it did not start.
    let said = Arc::new(Mutex::new(std::collections::VecDeque::new()));
    let reader = stderr.map(|s| tokio::spawn(last_lines(s, Arc::clone(&said))));
    match introduction().serve_with_lifecycle(transport, how).await {
        Ok(client) => Ok(client),
        Err(e) => {
            if let Some(r) = reader {
                let _ = tokio::time::timeout(std::time::Duration::from_millis(500), r).await;
            }
            let said: Vec<String> = said
                .lock()
                .map(|l| l.iter().cloned().collect())
                .unwrap_or_default();
            Err(if said.is_empty() {
                e.to_string()
            } else {
                let said = crate::redact::Redactor::new().text(&said.join(" / "));
                format!("{e}; it said: {said}")
            })
        }
    }
}

/// Keeps the last few lines of `from`, without control characters.
async fn last_lines(
    from: impl tokio::io::AsyncRead + Unpin,
    into: Arc<Mutex<std::collections::VecDeque<String>>>,
) {
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _};
    const LINES: usize = 3;
    const LINE: u64 = 16 * 1024;
    let mut reader = tokio::io::BufReader::new(from);
    let mut line = Vec::new();
    loop {
        line.clear();
        // A line without an end is taken in pieces, not all at once.
        match (&mut reader).take(LINE).read_until(b'\n', &mut line).await {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        let text: String = crate::tools::plain_text(&line)
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(300)
            .collect();
        if text.is_empty() {
            continue;
        }
        if let Ok(mut l) = into.lock() {
            l.push_back(text);
            while l.len() > LINES {
                l.pop_front();
            }
        }
    }
}

async fn connect_http(
    url: &str,
    cfg: &McpServerConfig,
    key: Option<&SecretString>,
    how: ClientLifecycleMode,
) -> Result<Client, String> {
    use rmcp::transport::StreamableHttpClientTransport;
    use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
    if cfg.key.is_some() && key.is_none() {
        return Err("its key is missing from the secret store".into());
    }
    let client = crate::provider::http::client()
        .map_err(|e| e.message)?
        .clone();
    let mut config = StreamableHttpClientTransportConfig::with_uri(url.to_owned());
    config.auth_header = key.map(|k| k.expose_secret().to_owned());
    let transport = StreamableHttpClientTransport::with_client(client, config);
    let client = introduction().serve_with_lifecycle(transport, how).await;
    client.map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    /// What an old server does with a request it does not know, before it is
    /// opened.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Unknown {
        Refuses,
        /// Says nothing at all.
        IsSilent,
        /// Ends, as those made with older versions of rmcp do.
        Ends,
        /// It is no old server: it has no `initialize`.
        IsNew,
    }

    /// Its starts, and the methods that came.
    type Heard = Arc<Mutex<Vec<String>>>;

    /// A minimal MCP server speaking JSON-RPC lines on a duplex pipe.
    async fn fake_server(stream: tokio::io::DuplexStream, kind: Unknown, heard: Heard) {
        let (r, mut w) = tokio::io::split(stream);
        let mut lines = BufReader::new(r).lines();
        let mut opened = kind == Unknown::IsNew;
        while let Ok(Some(line)) = lines.next_line().await {
            let msg: Value = serde_json::from_str(&line).expect("json");
            let method = msg["method"].as_str().unwrap_or_default().to_owned();
            heard.lock().expect("lock").push(method.clone());
            let Some(id) = msg.get("id").cloned() else {
                continue;
            };
            let version = &msg["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"];
            let unknown = json!({"error": {"code": -32601, "message": "unknown"}});
            let mut reply = match (method.as_str(), opened) {
                (_, true) if kind == Unknown::IsNew && version != "2026-07-28" => unknown,
                ("server/discover", true) => json!({"result": {
                    "supportedVersions": ["2026-07-28"], "capabilities": {"tools": {}},
                    "ttlMs": 0, "cacheScope": "private"
                }}),
                ("initialize", false) => {
                    opened = true;
                    assert_eq!(msg["params"]["protocolVersion"], "2025-11-25");
                    assert_eq!(msg["params"]["clientInfo"]["name"], "termos");
                    json!({"result": {
                        "protocolVersion": msg["params"]["protocolVersion"],
                        "capabilities": {"tools": {}},
                        "serverInfo": {"name": "fake", "version": "1"}
                    }})
                }
                ("tools/list", true) => json!({"result": {"tools": [{
                    "name": "shout",
                    "description": "Upper-cases text",
                    "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}
                }], "ttlMs": 0, "cacheScope": "private"}}),
                ("tools/call", true) => {
                    let text = msg["params"]["arguments"]["text"].as_str().unwrap_or("");
                    json!({"result": {
                        "content": [{"type": "text", "text": text.to_uppercase()}], "isError": false
                    }})
                }
                (_, false) if kind == Unknown::IsSilent => continue,
                (_, false) if kind == Unknown::Ends => return,
                _ => unknown,
            };
            reply["jsonrpc"] = json!("2.0");
            reply["id"] = id;
            if kind == Unknown::IsNew && reply["result"].is_object() {
                reply["result"]["resultType"] = json!("complete");
            }
            let mut out = serde_json::to_vec(&reply).expect("json");
            out.push(b'\n');
            if w.write_all(&out).await.is_err() {
                return;
            }
        }
    }

    /// Connects to a server of this kind, and says what it heard until then.
    async fn open(kind: Unknown, key: &str) -> (Client, Vec<String>) {
        let heard = Heard::default();
        let start = |how| {
            let (ours, theirs) = tokio::io::duplex(64 * 1024);
            heard.lock().expect("lock").push("start".into());
            tokio::spawn(fake_server(theirs, kind, heard.clone()));
            async move {
                let client = introduction().serve_with_lifecycle(tokio::io::split(ours), how);
                client.await.map_err(|e| e.to_string())
            }
        };
        let client = connect(key, start).await.expect("a connection");
        let heard = heard.lock().expect("lock").clone();
        let requests = heard
            .into_iter()
            .filter(|m| !m.starts_with("notifications"));
        (client, requests.collect())
    }

    async fn is_usable(client: Client) {
        let mut hub = Hub::default();
        hub.add("demo", client).await.expect("tools");
        let specs = hub.specs();
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].name, "mcp__demo__shout");
        assert!(
            specs[0]
                .description
                .starts_with("[MCP server demo] Upper-cases")
        );
        assert_eq!(hub.lookup("mcp__demo__shout"), Some(("demo", "shout")));
        let (text, failed) = hub.call("demo", "shout", &json!({"text": "hi"})).await;
        assert_eq!((text.as_str(), failed), ("HI", false));
        let (text, failed) = hub.call("nope", "x", &json!({})).await;
        assert!(failed && text.contains("not connected"));
        hub.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_new_server_is_not_opened() {
        for _ in 0..2 {
            let (client, heard) = open(Unknown::IsNew, "new").await;
            assert_eq!(heard, ["start", "server/discover"]);
            is_usable(client).await;
        }
    }

    /// However an old server takes the new way to ask, it is opened in the
    /// end, and at once the next time.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn old_servers_are_opened_as_before() {
        let once: &[&str] = &["start", "server/discover", "initialize"];
        let twice: &[&str] = &["start", "server/discover", "start", "initialize"];
        for (kind, first) in [
            (Unknown::Refuses, once),
            (Unknown::IsSilent, once),
            (Unknown::Ends, twice),
        ] {
            let key = format!("{kind:?}");
            let (client, heard) = open(kind, &key).await;
            assert_eq!(heard, first, "{kind:?}");
            is_usable(client).await;
            let (client, heard) = open(kind, &key).await;
            assert_eq!(heard, ["start", "initialize"], "{kind:?}");
            is_usable(client).await;
        }
        // One that was brought up to date in between.
        let (client, heard) = open(Unknown::IsNew, "Refuses").await;
        assert_eq!(heard, ["start", "initialize", "start", "server/discover"]);
        is_usable(client).await;
        let (_, heard) = open(Unknown::IsNew, "Refuses").await;
        assert_eq!(heard, ["start", "server/discover"]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_server_that_does_not_start_says_why() {
        let start = |_| async { Err("no such program".to_owned()) };
        let why = connect("none", start).await.expect_err("no server");
        assert_eq!(why, "no such program");
    }
}
