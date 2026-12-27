// SPDX-License-Identifier: GPL-3.0-or-later
//! MCP servers' tools for agents (ARCHITECTURE.md §11, D-063).
//!
//! A profile lists the servers it may use (`mcp-servers`); only those are
//! started, when a session starts, and stopped with it. A server with a
//! `command` runs as a child speaking MCP over stdio, inside the same
//! sandbox as commands (network only if `network = true`); one with a
//! `url` is reached over streamable HTTP, with a token from the secret
//! store or one the user signed in for ([`oauth`], D-161). Its tools reach
//! the model as `mcp__<server>__<tool>`, and every call goes through the
//! permission engine. What a server asks the user meanwhile goes to the
//! window ([`questions`]).

mod address;
pub mod callback;
mod http;
pub mod oauth;
pub mod questions;
mod signed;
pub mod tokens;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;

use rmcp::RoleClient;
use rmcp::model::{CallToolRequestParams, ContentBlock, ErrorData, ProtocolVersion};
use rmcp::service::{ClientLifecycleMode, ClientServiceExt as _, RunningService, ServiceError};
use rmcp::transport::auth::WWWAuthenticateParams;
use secrecy::{ExposeSecret, SecretString};
use serde_json::Value;
use termos_core::config::agents::{EnvValue, McpServerConfig, SandboxMode};
use tokio::sync::mpsc;

use crate::provider::ToolSpec;
use crate::sandbox::{self, Capabilities, Spec};
use questions::{Answer, Ask, Handler, Heard};
use signed::{Keeper, Signed};
use tokens::SignIns;

type Client = RunningService<RoleClient, Handler>;

/// Prefix of MCP tool names as the model sees them.
pub const PREFIX: &str = "mcp__";

/// A server wants the user to open a page before its tool can work, in the
/// words of MCP before 2026-07-28.
const PAGE_FIRST: i32 = -32042;
/// How often a call is made again after such a page.
const PAGES: usize = 3;
/// How long a server at an address may take until its tools are there:
/// somebody waits.
const TIME: Duration = Duration::from_secs(30);

/// The connected servers of one session.
#[derive(Default)]
pub struct Hub {
    /// As the profile lists them.
    names: Vec<String>,
    servers: BTreeMap<String, Server>,
    tools: Vec<(String, String, ToolSpec)>,
    /// Servers that did not start, and why.
    pub problems: Vec<String>,
    /// Those where the user has to sign in.
    signed_out: Mutex<BTreeMap<String, SignedOut>>,
    asks: Option<mpsc::UnboundedSender<Heard>>,
    sign_ins: Option<Arc<SignIns>>,
}

struct Server {
    client: Arc<Client>,
    /// The user is signed in there.
    keeper: Option<Arc<Keeper>>,
    /// They could sign in: it is reached over HTTP, and has no key.
    signs_in: bool,
}

impl Server {
    /// One that runs here.
    fn local(client: Client) -> Self {
        Self {
            client: Arc::new(client),
            keeper: None,
            signs_in: false,
        }
    }
}

/// A server where the user has to sign in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedOut {
    pub why: Why,
    /// The sign-in there was when it did not do ([`tokens::Mark::id`]): only
    /// another one is worth a try.
    pub sign_in: Option<String>,
}

/// Why the user has to sign in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Why {
    /// They are not signed in.
    Never,
    /// The service does not take the sign-in any more.
    Ended,
    /// The service does, and has renewed it. The server does not.
    NotTaken,
    /// It is not enough: the server wants these scopes.
    Scope(String),
}

/// Why a server cannot be used.
#[derive(Debug)]
enum Down {
    SignIn {
        why: Why,
        /// Its hint how.
        challenge: Option<String>,
    },
    Failed(String),
}

impl From<String> for Down {
    fn from(why: String) -> Self {
        Self::Failed(why)
    }
}

/// What goes with each request to a server.
enum Pass {
    None,
    /// In its header, after this word.
    Key(SecretString, Option<String>),
    SignIn(Arc<Keeper>),
}

impl std::fmt::Debug for Hub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Hub")
            .field("servers", &self.servers.keys().collect::<Vec<_>>())
            .field("tools", &self.tools.len())
            .finish()
    }
}

/// How to start a local server, and who is there for all of them.
pub struct Launch<'a> {
    pub caps: &'a Capabilities,
    pub mode: SandboxMode,
    pub helper: Option<&'a Path>,
    pub workspace: &'a Path,
    pub hidden: &'a [std::path::PathBuf],
    /// Takes what they ask the user.
    pub asks: Option<mpsc::UnboundedSender<Heard>>,
    pub sign_ins: Option<Arc<SignIns>>,
}

impl Hub {
    /// Starts each named server; one that fails is reported in
    /// [`Hub::problems`] and left out. `keys`: the secrets their settings
    /// name, by those names.
    pub async fn start(
        names: &[String],
        configs: &BTreeMap<String, McpServerConfig>,
        keys: &BTreeMap<String, SecretString>,
        launch: &Launch<'_>,
    ) -> Self {
        let mut hub = Self {
            names: names.to_vec(),
            asks: launch.asks.clone(),
            sign_ins: launch.sign_ins.clone(),
            ..Self::default()
        };
        for name in names {
            let Some(cfg) = configs.get(name) else {
                hub.problems.push(format!(
                    "MCP server {name} is not configured under [agents.mcp]"
                ));
                continue;
            };
            let started = match (&cfg.url, oauth::problem(cfg)) {
                (_, Some(why)) => Err(why),
                (Some(_), None) => match in_time(hub.connect(name, cfg, keys)).await {
                    Err(Down::Failed(why)) => Err(why),
                    // The window says it.
                    Err(Down::SignIn { .. }) | Ok(()) => continue,
                },
                (None, None) => {
                    let handler = Handler::new(name, hub.asks.clone());
                    let start = |how| spawn_stdio(cfg, keys, launch, handler.clone(), how);
                    match connect(&cfg.command.join("\0"), start).await {
                        Ok(client) => {
                            let added = hub.add(name, Server::local(client)).await;
                            added.map_err(|e| e.to_string())
                        }
                        Err(e) => Err(e),
                    }
                }
            };
            if let Err(e) = started {
                hub.problems.push(format!("MCP server {name}: {e}"));
            }
        }
        hub
    }

    /// Connects to the server `name` at an address, also in the place of an
    /// earlier connection.
    async fn connect(
        &mut self,
        name: &str,
        cfg: &McpServerConfig,
        keys: &BTreeMap<String, SecretString>,
    ) -> Result<(), Down> {
        let url = cfg.url.as_deref().unwrap_or_default();
        let sign_ins = self.sign_ins.as_ref().filter(|_| tokens::can_keep(name));
        let marked = |s: &&Arc<SignIns>| s.mark(name).is_some_and(|m| m.url == url);
        let pass = match &cfg.key {
            Some(r) => {
                let key = keys.get(r.name()).cloned();
                let key = key.ok_or("its key is missing from the secret store".to_owned())?;
                Pass::Key(key, cfg.key_scheme.clone())
            }
            None => match sign_ins.filter(marked) {
                Some(s) => Pass::SignIn(Arc::new(Keeper::new(name, url, Arc::clone(s)))),
                None => Pass::None,
            },
        };
        let keeper = match &pass {
            Pass::SignIn(k) => Some(Arc::clone(k)),
            _ => None,
        };
        let handler = Handler::new(name, self.asks.clone());
        let connected = match connect_http(url, &pass, handler).await {
            Ok(client) => {
                let server = Server {
                    client: Arc::new(client),
                    keeper,
                    signs_in: cfg.key.is_none(),
                };
                self.remove(name).await;
                // Some say only now that they want a sign-in.
                let added = self.add(name, server).await;
                added.map_err(|e| masked(down(e.auth_challenge(), &e.to_string(), &pass), &pass))
            }
            Err(e) => Err(e),
        };
        match &connected {
            Ok(()) => {
                self.signed_out_now().remove(name);
            }
            Err(Down::SignIn { why, .. }) => self.is_signed_out(name, why.clone()),
            Err(Down::Failed(_)) => {}
        }
        connected
    }

    /// The same for one the user has signed in to since, with how many tools
    /// it has. `Err(None)`: it wants a sign-in still ([`Hub::signed_out`]).
    pub async fn connect_again(
        &mut self,
        name: &str,
        cfg: &McpServerConfig,
    ) -> Result<usize, Option<String>> {
        let none = BTreeMap::new();
        match in_time(self.connect(name, cfg, &none)).await {
            Ok(()) => Ok(self.tools.iter().filter(|(s, ..)| s == name).count()),
            Err(Down::Failed(why)) => Err(Some(why)),
            Err(Down::SignIn { .. }) => Err(None),
        }
    }

    async fn remove(&mut self, name: &str) {
        self.tools.retain(|(s, ..)| s != name);
        if let Some(server) = self.servers.remove(name) {
            server.end().await;
        }
    }

    fn signed_out_now(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, SignedOut>> {
        // A map of names is whole, whatever panicked.
        let map = self.signed_out.lock();
        map.unwrap_or_else(PoisonError::into_inner)
    }

    fn is_signed_out(&self, name: &str, why: Why) {
        let mark = self.sign_ins.as_ref().and_then(|s| s.mark(name));
        let is_good = mark.as_ref().is_some_and(|m| m.renews && !m.is_over());
        let why = match why {
            Why::Ended if is_good => Why::NotTaken,
            why => why,
        };
        let sign_in = mark.map(|m| m.id);
        self.signed_out_now()
            .insert(name.to_owned(), SignedOut { why, sign_in });
    }

    /// The servers where the user has to sign in, and why.
    pub fn signed_out(&self) -> BTreeMap<String, SignedOut> {
        self.signed_out_now().clone()
    }

    /// Tokens that went to a server or came from its service since this was
    /// asked: a result can repeat them.
    pub fn new_secrets(&self) -> Vec<SecretString> {
        let keepers = self.servers.values().filter_map(|s| s.keeper.as_ref());
        keepers.flat_map(|k| k.new_secrets()).collect()
    }

    /// Adds a connected server, listing its tools.
    async fn add(&mut self, name: &str, server: Server) -> Result<(), ServiceError> {
        let tools = server.client.list_all_tools().await?;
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
        // The model's list stays the same when a server comes back.
        let names = &self.names;
        self.tools
            .sort_by_key(|(server, ..)| names.iter().position(|n| n == server));
        self.servers.insert(name.to_owned(), server);
        Ok(())
    }

    /// The tools to offer the model.
    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools.iter().map(|(_, _, s)| s.clone()).collect()
    }

    /// How many bytes the tools of each server take in every request, the most
    /// first.
    pub(crate) fn sizes(&self) -> Vec<(&str, usize)> {
        let mut sizes: BTreeMap<&str, usize> = BTreeMap::new();
        for (server, _, spec) in &self.tools {
            *sizes.entry(server).or_default() += serde_json::to_string(spec).map_or(0, |s| s.len());
        }
        let mut sizes: Vec<_> = sizes.into_iter().collect();
        sizes.sort_by_key(|(_, size)| std::cmp::Reverse(*size));
        sizes
    }

    /// `text` without the tokens that went to a server or came from its
    /// service since [`Hub::new_secrets`] was asked: one can have been renewed
    /// in the call that `text` came from.
    pub(crate) fn without_new_secrets(&self, text: &str) -> String {
        let mut secrets = crate::redact::Redactor::new();
        let keepers = self.servers.values().filter_map(|s| s.keeper.as_ref());
        keepers.for_each(|k| k.adds_new_secrets(&mut secrets));
        secrets.text_known(text)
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
        let Some(at) = self.servers.get(server) else {
            return (format!("MCP server {server} is not connected"), true);
        };
        let client = &at.client;
        let mut params = CallToolRequestParams::new(tool.to_owned());
        params.arguments = args.as_object().cloned();
        let handler = client.service();
        let _calling = handler.begins();
        // Of an earlier request.
        let _ = at.keeper.as_ref().and_then(|k| k.trouble());
        let mut pages = 0;
        let result = loop {
            let result = client.call_tool(params.clone()).await;
            let first = match &result {
                Err(ServiceError::McpError(e)) if e.code.0 == PAGE_FIRST => e,
                _ => break result,
            };
            if pages == PAGES {
                return (page_first(server, first, "it still does"), true);
            }
            pages += 1;
            match open_pages(handler, first).await {
                Some(Answer::Accept(_)) => {}
                None => return (page_first(server, first, "does not say which"), true),
                Some(no) => {
                    let what = format!("the user {} that", no.word());
                    return (page_first(server, first, &what), true);
                }
            }
        };
        let e = match result {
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
                return (text, result.is_error.unwrap_or(false));
            }
            Err(e) => e,
        };
        if let Some(why) = at.keeper.as_ref().and_then(|k| k.trouble()) {
            return (format!("MCP server {server}: {why}"), true);
        }
        let refused = match &e {
            ServiceError::TransportSend(_) => {
                wants_sign_in(e.auth_challenge(), &e.to_string(), at.keeper.is_some())
            }
            _ => None,
        };
        if let Some(why) = refused {
            let text = if at.signs_in {
                self.is_signed_out(server, why);
                "the user has to sign in there first. TermOS has told them how"
            } else {
                "it does not take its key any more, or the key does not allow this"
            };
            return (format!("MCP server {server} did not do it: {text}."), true);
        }
        let text = match e {
            ServiceError::UnexpectedResponse => format!(
                "MCP server {server} answered in a way TermOS does not know. It may have asked the \
                 user something in a form that cannot be shown here."
            ),
            e => format!("MCP error: {}", in_words(&e.to_string())),
        };
        (text, true)
    }

    /// Stops every server.
    pub async fn shutdown(self) {
        for (_, server) in self.servers {
            server.end().await;
        }
    }
}

impl Server {
    async fn end(self) {
        if let Ok(client) = Arc::try_unwrap(self.client) {
            let _ = client.cancel().await;
        }
        if let Some(keeper) = self.keeper {
            keeper.settle().await;
        }
    }
}

/// What the model reads when a page had to be opened first: not its address,
/// which can be good for a sign-in.
fn page_first(server: &str, e: &ErrorData, then: &str) -> String {
    let words = e
        .message
        .split_whitespace()
        .map(|w| if w.contains("://") { "(an address)" } else { w });
    let said = words.collect::<Vec<_>>().join(" ");
    format!(
        "MCP server {server} wants the user to open a page before it goes on, and {then}. It said: \
         {said}"
    )
}

/// Asks the user to open the pages that the error names, one after the other.
/// `None`: it names none.
async fn open_pages(handler: &Handler, e: &ErrorData) -> Option<Answer> {
    let pages = e.data.as_ref().and_then(|d| d.get("elicitations"));
    let pages = pages.and_then(Value::as_array);
    let mut answer = None;
    for page in pages.into_iter().flatten().take(PAGES) {
        let text = |k: &str| page.get(k).and_then(Value::as_str).unwrap_or_default();
        let ask = questions::Page::of(text("message"), text("url"));
        let said = answer.insert(handler.ask(ask.map(Ask::Page)).await);
        if !matches!(said, Answer::Accept(_)) {
            break;
        }
    }
    answer
}

/// What went wrong, without rmcp's names for its own parts.
fn in_words(error: &str) -> &str {
    let said = error.rsplit_once("] error: ").map_or(error, |(_, e)| e);
    let end = said.rfind(", when send ").unwrap_or(said.len());
    let said = &said[..end];
    said.strip_prefix("Client error: ").unwrap_or(said)
}

/// An answer 401 without the header that belongs to it.
fn is_401(text: &str) -> bool {
    text.contains("HTTP 401")
}

/// Whether a server refused for want of a sign-in: its `challenge`, or what
/// the error says.
fn wants_sign_in(challenge: Option<&str>, error: &str, signed_in: bool) -> Option<Why> {
    let known = if signed_in { Why::Ended } else { Why::Never };
    let Some(challenge) = challenge else {
        return is_401(error).then_some(known);
    };
    // It is needed only for relative addresses, which are not looked at here.
    let base = reqwest::Url::parse("http://localhost/").ok()?;
    let says = WWWAuthenticateParams::parse(challenge, &base);
    if !says.is_insufficient_scope() {
        // A refusal for another reason has no such header.
        return Some(known);
    }
    Some(Why::Scope(questions::line(
        &says.scope.unwrap_or_default(),
        200,
    )))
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
async fn connect<E: Refusal, F: Future<Output = Result<Client, E>>>(
    key: &str,
    start: impl Fn(ClientLifecycleMode) -> F,
) -> Result<Client, E> {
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
        Err(e) if e.is_final() => return Err(e),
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

/// Why a server did not answer, as far as another try goes.
trait Refusal {
    /// It would say the same again.
    fn is_final(&self) -> bool {
        false
    }
}

impl Refusal for String {}

impl Refusal for Down {
    fn is_final(&self) -> bool {
        matches!(self, Self::SignIn { .. })
    }
}

async fn spawn_stdio(
    cfg: &McpServerConfig,
    keys: &BTreeMap<String, SecretString>,
    launch: &Launch<'_>,
    handler: Handler,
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
        // The user's own secrets are taken out below. The helper would take
        // those out, too, that this server is given.
        keep_env: true,
        git_writable: false,
    };
    let argv = sandbox::wrap(&spec, launch.caps, launch.mode, launch.helper, &cfg.command)
        .map_err(|e| e.to_string())?;
    let mut cmd = tokio::process::Command::new(&argv[0]);
    cmd.args(&argv[1..]).current_dir(launch.workspace);
    for k in sandbox::secret_env_names(std::env::vars()) {
        cmd.env_remove(k);
    }
    let mut secrets = crate::redact::Redactor::new();
    for (k, v) in &cfg.env {
        match v {
            EnvValue::Plain(v) => {
                if sandbox::is_secret_env(k) {
                    secrets.add(&SecretString::from(v.clone()));
                }
                cmd.env(k, v)
            }
            EnvValue::Secret(r) => {
                let secret = keys.get(r.name());
                let secret = secret.ok_or_else(|| {
                    format!("{} (for {k}) is missing from the secret store", r.name())
                })?;
                secrets.add(secret);
                cmd.env(k, secret.expose_secret())
            }
        };
    }
    let (transport, stderr) = rmcp::transport::TokioChildProcess::builder(cmd)
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot start {}: {e}", cfg.command[0]))?;
    // Read for as long as it runs, so it never waits for a full pipe; the
    // last lines say why it did not start.
    let said = Arc::new(Mutex::new(std::collections::VecDeque::new()));
    let reader = stderr.map(|s| tokio::spawn(last_lines(s, Arc::clone(&said))));
    match handler.serve_with_lifecycle(transport, how).await {
        Ok(client) => Ok(client),
        Err(e) => {
            if let Some(r) = reader {
                let _ = tokio::time::timeout(Duration::from_millis(500), r).await;
            }
            let said: Vec<String> = said
                .lock()
                .map(|l| l.iter().cloned().collect())
                .unwrap_or_default();
            Err(if said.is_empty() {
                e.to_string()
            } else {
                let said = secrets.text(&said.join(" / "));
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

/// What `connects` comes to, when it does not take too long.
async fn in_time<T>(connects: impl Future<Output = Result<T, Down>>) -> Result<T, Down> {
    let done = tokio::time::timeout(TIME, connects).await;
    done.unwrap_or_else(|_| Err(Down::Failed("it does not answer".into())))
}

/// Connects to a server at an address.
async fn connect_http(url: &str, pass: &Pass, handler: Handler) -> Result<Client, Down> {
    let client = open_http(url, pass, handler).await;
    client.map_err(|e| masked(e, pass))
}

/// A server's words can repeat what it was sent.
fn masked(e: Down, pass: &Pass) -> Down {
    let Down::Failed(why) = e else { return e };
    let mut secrets = crate::redact::Redactor::new();
    match pass {
        Pass::None => {}
        Pass::Key(key, _) => secrets.add(key),
        Pass::SignIn(k) => k.new_secrets().iter().for_each(|s| secrets.add(s)),
    }
    Down::Failed(secrets.text(&why))
}

async fn open_http(url: &str, pass: &Pass, handler: Handler) -> Result<Client, Down> {
    use rmcp::transport::StreamableHttpClientTransport as Transport;
    use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
    let http = crate::provider::http::client(url).map_err(|e| e.message)?;
    let mut config = StreamableHttpClientTransportConfig::with_uri(url.to_owned());
    let mut keeper = None;
    match pass {
        Pass::None => {}
        Pass::Key(key, None) => config.auth_header = Some(key.expose_secret().to_owned()),
        Pass::Key(key, Some(scheme)) => {
            let value = SecretString::from(format!("{scheme} {}", key.expose_secret()));
            let value = ::http::HeaderValue::from_str(value.expose_secret());
            let mut value = value.map_err(|_| "its key does not fit into a header".to_owned())?;
            value.set_sensitive(true);
            config
                .custom_headers
                .insert(::http::header::AUTHORIZATION, value);
        }
        Pass::SignIn(k) => keeper = Some(Arc::clone(k)),
    }
    let start = |how| {
        let (config, handler, keeper) = (config.clone(), handler.clone(), keeper.clone());
        async move {
            let http = http.clone();
            let client = match keeper {
                Some(keeper) => {
                    let signed = Signed { http, keeper };
                    let transport = Transport::with_client(signed, config);
                    handler.serve_with_lifecycle(transport, how).await
                }
                None => {
                    let transport = Transport::with_client(http, config);
                    handler.serve_with_lifecycle(transport, how).await
                }
            };
            client.map_err(|e| down(e.auth_challenge(), &e.to_string(), pass))
        }
    };
    connect(url, start).await
}

/// What a failed connection means, by the server's `challenge` and what the
/// error says.
fn down(challenge: Option<&str>, error: &str, pass: &Pass) -> Down {
    let signed_in = matches!(pass, Pass::SignIn(_));
    let refused = wants_sign_in(challenge, error, signed_in);
    let failed = || Down::Failed(in_words(error).to_owned());
    let challenge = challenge.map(str::to_owned);
    match (pass, refused) {
        (Pass::Key(..), Some(Why::Scope(scope))) => {
            Down::Failed(format!("its key does not allow enough: it wants {scope}"))
        }
        (Pass::Key(..), Some(_)) => Down::Failed("it did not take the key".into()),
        (Pass::SignIn(k), refused) => match (k.trouble(), refused) {
            (Some(why), _) => Down::Failed(why),
            (None, Some(why)) => Down::SignIn { why, challenge },
            (None, None) => failed(),
        },
        (Pass::None, Some(why)) => Down::SignIn { why, challenge },
        (_, None) => failed(),
    }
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
                let handler = Handler::new("demo", None);
                let client = handler.serve_with_lifecycle(tokio::io::split(ours), how);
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
        hub.add("demo", Server::local(client)).await.expect("tools");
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

    #[test]
    fn errors_say_what_went_wrong_and_no_more() {
        let of = "Send message error Transport [rmcp::x::Worker<rmcp::y::Client>] error: Client \
                  error: error sending request for url (http://box/mcp), when send initialize \
                  request";
        assert_eq!(
            in_words(of),
            "error sending request for url (http://box/mcp)"
        );
        assert_eq!(in_words("Mcp error: -32000: no"), "Mcp error: -32000: no");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_server_that_does_not_start_says_why() {
        let start = |_| async { Err("no such program".to_owned()) };
        let why = connect("none", start).await.expect_err("no server");
        assert_eq!(why, "no such program");
    }
}
