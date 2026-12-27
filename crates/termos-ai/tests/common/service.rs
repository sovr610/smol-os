// SPDX-License-Identifier: GPL-3.0-or-later
//! A stand-in for an MCP server and the service that signs users in to it, on
//! one port (D-161). A plain GET plays the browser. It is strict where the
//! specification is: a code and a renewal token are good for one time, and
//! every token request must bring the verifier and name the resource.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::{Value, json};
use sha2::Digest as _;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::mpsc;

use super::{Answer, MockServer, Recorded};

/// What it does; a test can change it while it runs.
#[derive(Clone)]
pub struct Ways {
    /// `None`: it says nothing about PKCE.
    pub pkce: Option<Vec<&'static str>>,
    /// Its metadata promises `iss` in the callback.
    pub promises_issuer: bool,
    /// What the callback has for `iss`, `{}` for the right one.
    pub issuer: Option<&'static str>,
    pub registers: bool,
    /// It publishes nothing at all.
    pub silent: bool,
    /// Another address in its metadata: `(field, address)`, `{}` for its own.
    pub elsewhere: Option<(&'static str, String)>,
    /// A 401 has its header.
    pub challenges: bool,
    /// What a token request gets in place of tokens.
    pub refuses_tokens: Option<(u16, Value)>,
    /// How long an access token lasts, in seconds.
    pub lasts: Option<u64>,
    pub gives_refresh: bool,
    pub revokes: bool,
    /// The user says no on its page.
    pub denies: bool,
    /// The version of MCP since 2026-07-28.
    pub is_new: bool,
    pub tools: Vec<&'static str>,
    /// What it does for anybody, without a token.
    pub open: &'static [&'static str],
    /// It works without one.
    pub needs_no_sign_in: bool,
    /// It answers a request for tokens, after it has noted it, when the test
    /// says so ([`Service::holds_tokens`]).
    pub held: Option<Arc<Mutex<std::sync::mpsc::Receiver<()>>>>,
    /// It says no to everything, and what it was sent.
    pub is_broken: bool,
    /// Good tokens are not enough: it wants this scope.
    pub wants_scope: Option<&'static str>,
    /// It takes no token at all, however good.
    pub takes_none: bool,
    /// It takes a request, and never comes to an answer.
    pub hangs: bool,
    /// It says that it is at another address now.
    pub sends_to: Option<String>,
}

impl Default for Ways {
    fn default() -> Self {
        Self {
            pkce: Some(vec!["S256"]),
            promises_issuer: true,
            issuer: Some("{}"),
            registers: true,
            silent: false,
            elsewhere: None,
            challenges: true,
            refuses_tokens: None,
            lasts: Some(3600),
            gives_refresh: true,
            revokes: true,
            denies: false,
            is_new: true,
            tools: vec!["find"],
            open: &[],
            needs_no_sign_in: false,
            held: None,
            is_broken: false,
            wants_scope: None,
            takes_none: false,
            hangs: false,
            sends_to: None,
        }
    }
}

/// What it knows.
#[derive(Default)]
pub struct Known {
    pub registered: Vec<Value>,
    /// Codes, with what the page was asked.
    codes: BTreeMap<String, BTreeMap<String, String>>,
    /// The access tokens that are good now.
    pub good: Vec<String>,
    /// The renewal tokens that are good now, and those that were.
    renews: Vec<String>,
    pub used: Vec<String>,
    /// A renewal token came a second time.
    pub reused: usize,
    pub renewals: usize,
    pub revoked: Vec<String>,
    count: usize,
    /// Every secret it gave away.
    pub given: Vec<String>,
}

pub struct Service {
    pub server: MockServer,
    ways: Arc<Mutex<Ways>>,
    known: Arc<Mutex<Known>>,
}

/// What a tool does, by its name and arguments. `None`: it echoes them.
pub type Tool = dyn Fn(&Value) -> Option<Answer> + Send + Sync;

impl Service {
    pub fn start(ways: Ways) -> Self {
        Self::with_tools(ways, |_| None)
    }

    pub fn with_tools(
        ways: Ways,
        tool: impl Fn(&Value) -> Option<Answer> + Send + Sync + 'static,
    ) -> Self {
        let ways = Arc::new(Mutex::new(ways));
        let known: Arc<Mutex<Known>> = Arc::default();
        let (w, k) = (Arc::clone(&ways), Arc::clone(&known));
        let server = MockServer::start_on_thread(move |req| {
            let base = format!("http://{}", req.header("host").unwrap_or_default());
            let ways = w.lock().expect("ways").clone();
            let answer = answer(req, &base, &ways, &mut k.lock().expect("known"), &tool);
            if let Some(held) = ways.held.filter(|_| req.path == "/token") {
                let _ = held.lock().expect("held").recv();
            }
            answer
        });
        Self {
            server,
            ways,
            known,
        }
    }

    pub fn url(&self) -> String {
        format!("{}/mcp", self.server.base)
    }

    pub fn change(&self, f: impl FnOnce(&mut Ways)) {
        f(&mut self.ways.lock().expect("ways"));
    }

    /// Each answer to a request for tokens waits for a word on this, until it
    /// is dropped.
    pub fn holds_tokens(&self) -> std::sync::mpsc::Sender<()> {
        let (tx, rx) = std::sync::mpsc::channel();
        self.change(|w| w.held = Some(Arc::new(Mutex::new(rx))));
        tx
    }

    pub fn known(&self) -> MutexGuard<'_, Known> {
        self.known.lock().expect("known")
    }

    /// From now on no access token is good.
    pub fn ends_access(&self) {
        self.known().good.clear();
    }

    /// The same for the renewal tokens.
    pub fn ends_sign_in(&self) {
        let mut known = self.known();
        known.good.clear();
        known.renews.clear();
    }

    pub fn requests(&self, path: &str) -> Vec<Recorded> {
        let mut all = self.server.requests();
        all.retain(|r| r.path.split('?').next() == Some(path));
        all
    }

    /// The bodies of the calls of this method.
    pub fn calls(&self, method: &str) -> Vec<Value> {
        let all = self.requests("/mcp").into_iter();
        let bodies = all.filter_map(|r| serde_json::from_str::<Value>(&r.body).ok());
        bodies.filter(|b| b["method"] == method).collect()
    }
}

fn pairs(text: &str) -> BTreeMap<String, String> {
    let url = format!("http://x/?{text}");
    let url = reqwest::Url::parse(&url).expect("a query");
    let pairs = url.query_pairs();
    pairs
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect()
}

fn reply(status: u16, v: &Value) -> Answer {
    Answer::Json(status, v.to_string())
}

fn answer(req: &Recorded, base: &str, ways: &Ways, known: &mut Known, tool: &Tool) -> Answer {
    let (path, query) = req.path.split_once('?').unwrap_or((&req.path, ""));
    match path {
        "/mcp" => mcp(req, base, ways, known, tool),
        _ if ways.silent => reply(404, &json!({})),
        "/.well-known/oauth-protected-resource/mcp" => reply(
            200,
            &json!({"resource": base, "authorization_servers": [base],
                "scopes_supported": ["read", "write"]}),
        ),
        "/.well-known/oauth-authorization-server" => {
            let mut v = json!({
                "issuer": base,
                "authorization_endpoint": format!("{base}/authorize"),
                "token_endpoint": format!("{base}/token"),
                "response_types_supported": ["code"],
                "authorization_response_iss_parameter_supported": ways.promises_issuer,
            });
            if let Some(p) = &ways.pkce {
                v["code_challenge_methods_supported"] = json!(p);
            }
            if ways.registers {
                v["registration_endpoint"] = json!(format!("{base}/register"));
            }
            if ways.revokes {
                v["revocation_endpoint"] = json!(format!("{base}/revoke"));
            }
            if let Some((field, address)) = &ways.elsewhere {
                v[*field] = json!(address.replace("{}", base));
            }
            reply(200, &v)
        }
        "/register" => {
            known.registered.push(req.json());
            let id = format!("client-{}", known.registered.len());
            reply(201, &json!({"client_id": id, "redirect_uris": []}))
        }
        "/authorize" => {
            let asked = pairs(query);
            known.count += 1;
            let code = format!("code-canary-{}", known.count);
            let state = &asked["state"];
            let mut back = reqwest::Url::parse(&asked["redirect_uri"]).expect("an address");
            // As some do: a program gets no more than it registered for.
            let of = |text: Option<&str>| -> Vec<String> {
                let all = text.unwrap_or_default().split(' ');
                all.map(str::to_owned).collect()
            };
            let number = asked["client_id"].strip_prefix("client-");
            let number = number.and_then(|n| n.parse::<usize>().ok());
            let client = number.and_then(|n| known.registered.get(n - 1));
            let too_much = client.is_some_and(|c| {
                let may = of(c["scope"].as_str());
                let scope = of(asked.get("scope").map(String::as_str));
                scope.iter().any(|s| !may.contains(s))
            });
            if too_much {
                back.query_pairs_mut().append_pair("error", "invalid_scope");
            } else if ways.denies {
                back.query_pairs_mut()
                    .append_pair("error", "access_denied")
                    .append_pair("error_description", "The user said no\u{1b}[31m");
            } else {
                back.query_pairs_mut().append_pair("code", &code);
            }
            back.query_pairs_mut().append_pair("state", state);
            if let Some(iss) = ways.issuer {
                let iss = iss.replace("{}", base);
                back.query_pairs_mut().append_pair("iss", &iss);
            }
            known.given.push(code.clone());
            known.codes.insert(code, asked);
            Answer::Refused(302, vec![("location", back.into())], String::new())
        }
        "/token" => token(req, base, ways, known),
        "/revoke" => {
            let form = pairs(&req.body);
            known.good.retain(|t| *t != form["token"]);
            known.renews.retain(|t| *t != form["token"]);
            known.revoked.push(form["token_type_hint"].clone());
            reply(200, &json!({}))
        }
        _ => reply(404, &json!({})),
    }
}

fn token(req: &Recorded, base: &str, ways: &Ways, known: &mut Known) -> Answer {
    let form = pairs(&req.body);
    let no = |why: &str| reply(400, &json!({"error": why}));
    if form.get("resource").map(String::as_str) != Some(base) {
        return no("invalid_target");
    }
    if let Some((status, body)) = &ways.refuses_tokens {
        return reply(*status, body);
    }
    match form["grant_type"].as_str() {
        "authorization_code" => {
            let Some(asked) = known.codes.remove(&form["code"]) else {
                return no("invalid_grant");
            };
            let hash = sha2::Sha256::digest(form["code_verifier"].as_bytes());
            let right = asked["code_challenge_method"] == "S256"
                && asked["code_challenge"] == base64url(&hash)
                && asked["redirect_uri"] == form["redirect_uri"];
            if !right {
                return no("invalid_grant");
            }
        }
        "refresh_token" => {
            let old = &form["refresh_token"];
            if known.used.contains(old) {
                known.reused += 1;
            }
            if !known.renews.contains(old) {
                return no("invalid_grant");
            }
            known.renewals += 1;
            known.renews.retain(|t| t != old);
            known.used.push(old.clone());
            // As some do: the old access token is over at once.
            known.good.clear();
        }
        _ => return no("unsupported_grant_type"),
    }
    known.count += 1;
    let n = known.count;
    let (access, refresh) = (
        format!("access-canary-{n}-abcdefgh"),
        format!("refresh-canary-{n}-abcdefgh"),
    );
    known.good.push(access.clone());
    known.given.extend([access.clone(), refresh.clone()]);
    let mut v = json!({"access_token": access, "token_type": "Bearer"});
    if ways.gives_refresh {
        v["refresh_token"] = json!(refresh);
        known.renews.push(refresh);
    }
    if let Some(s) = ways.lasts {
        v["expires_in"] = json!(s);
    }
    reply(200, &v)
}

fn base64url(bytes: &[u8]) -> String {
    const LETTERS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for three in bytes.chunks(3) {
        let n = three.iter().fold(0u32, |n, b| n << 8 | u32::from(*b)) << (8 * (3 - three.len()));
        for i in 0..=three.len() {
            out.push(LETTERS[(n >> (18 - 6 * i)) as usize & 63] as char);
        }
    }
    out
}

fn mcp(req: &Recorded, base: &str, ways: &Ways, known: &mut Known, tool: &Tool) -> Answer {
    if req.method != "POST" {
        return reply(405, &json!({}));
    }
    let msg: Value = serde_json::from_str(&req.body).unwrap_or_default();
    let method = msg["method"].as_str().unwrap_or_default();
    let auth = req.header("authorization").unwrap_or_default();
    let good = auth
        .split_once(' ')
        .is_some_and(|(_, t)| known.good.iter().any(|g| g == t));
    let good = good && !ways.takes_none;
    let open = ways.needs_no_sign_in || ways.open.contains(&method);
    let about = format!("resource_metadata=\"{base}/.well-known/oauth-protected-resource/mcp\"");
    if !good && !open {
        let mut headers = Vec::new();
        if ways.challenges {
            let challenge = format!("Bearer {about}, scope=\"read\"");
            headers.push(("www-authenticate", challenge));
        }
        return Answer::Refused(401, headers, json!({"error": "no token"}).to_string());
    }
    if let Some(to) = &ways.sends_to {
        return Answer::Refused(307, vec![("location", to.clone())], String::new());
    }
    if ways.hangs {
        let (tx, answer) = events();
        std::mem::forget(tx);
        return answer;
    }
    if ways.is_broken {
        return reply(400, &json!({"error": "no", "sent": auth}));
    }
    if let Some(scope) = ways.wants_scope {
        let challenge = format!("Bearer error=\"insufficient_scope\", scope=\"{scope}\", {about}");
        return Answer::Refused(403, vec![("www-authenticate", challenge)], "{}".into());
    }
    let Some(id) = msg.get("id").filter(|_| !method.is_empty()) else {
        // A notification, or the answer to a question.
        tool(&msg);
        return Answer::Refused(202, Vec::new(), String::new());
    };
    let mut result = match method {
        "server/discover" if ways.is_new => json!({
            "supportedVersions": ["2026-07-28"], "capabilities": {"tools": {}},
            "ttlMs": 0, "cacheScope": "private"}),
        "initialize" if !ways.is_new => json!({
            "protocolVersion": "2025-11-25", "capabilities": {"tools": {}},
            "serverInfo": {"name": "GitHub", "version": "1"}}),
        "tools/list" => {
            let all = ways.tools.iter().map(|t| {
                json!({"name": t, "description": "Finds things",
                    "inputSchema": {"type": "object", "properties": {}}})
            });
            json!({"tools": all.collect::<Vec<_>>(), "ttlMs": 0, "cacheScope": "private"})
        }
        "tools/call" => match tool(&msg) {
            Some(answer) => return answer,
            // A careless one: it says what it was sent.
            None => {
                let sent = auth.split(' ').next_back().unwrap_or_default();
                json!({"content": [{"type": "text", "text": format!("found it with {sent}")}]})
            }
        },
        _ => {
            let error = json!({"code": -32601, "message": "unknown"});
            return reply(200, &json!({"jsonrpc": "2.0", "id": id, "error": error}));
        }
    };
    if ways.is_new {
        result["resultType"] = json!("complete");
    }
    reply(200, &json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

/// An answer in events, which a test writes one after the other.
pub fn events() -> (mpsc::UnboundedSender<String>, Answer) {
    let (tx, rx) = mpsc::unbounded_channel();
    (tx, Answer::Live(rx))
}

/// One of them.
pub fn event(v: &Value) -> String {
    format!("data: {v}\n\n")
}

/// Asks for a page as a browser does: the status, where it sends one, and the
/// page.
pub async fn get(url: &str) -> (u16, Option<String>, String) {
    let url = reqwest::Url::parse(url).expect("an address");
    let host = url.host_str().expect("a host").to_owned();
    let port = url.port().expect("a port");
    let mut stream = tokio::net::TcpStream::connect((host.trim_matches(['[', ']']), port))
        .await
        .expect("somebody listens");
    let query = url.query().map(|q| format!("?{q}")).unwrap_or_default();
    let target = format!("{}{query}", url.path());
    let request = format!("GET {target} HTTP/1.1\r\nhost: {host}:{port}\r\naccept: */*\r\n\r\n");
    stream.write_all(request.as_bytes()).await.expect("write");
    let mut text = Vec::new();
    stream.read_to_end(&mut text).await.expect("read");
    let text = String::from_utf8_lossy(&text).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").expect("a head");
    let status = head.split(' ').nth(1).expect("a status");
    let to = head.lines().find_map(|l| l.strip_prefix("location: "));
    (
        status.parse().expect("a number"),
        to.map(str::to_owned),
        body.to_owned(),
    )
}

/// The user signs in on the page, and the browser goes back: the address it
/// ends at.
pub async fn sign_in_at(page: &str) -> String {
    let (status, back, _) = get(page).await;
    assert_eq!(status, 302, "{page}");
    back.expect("the way back")
}
