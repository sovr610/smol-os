// SPDX-License-Identifier: GPL-3.0-or-later
//! Signing in to an MCP server, and out again (D-161).
//!
//! rmcp does the protocol: discovery, PKCE, registration and the exchange.
//! What it leaves to its caller is here: refusing a service that does not
//! protect sign-ins, saying whose page is opened, waiting for the browser, and
//! words for the user. The page is opened by who calls this, after the user's
//! own command.

use std::sync::Arc;
use std::time::Duration;

use reqwest::Url;
use rmcp::transport::auth::{
    AuthError, AuthorizationManager, AuthorizationMetadata, OAuthClientConfig, OAuthTokenResponse,
};
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Value, json};
use termos_core::config::agents::McpServerConfig;
use tokio::sync::mpsc;

use super::callback::{self, Answer, Listener};
use super::http::Http;
use super::questions::Handler;
use super::tokens::{Client, Endpoints, Entry, Tokens, now};
use super::{Down, address};
use crate::redact::Redactor;

/// How long the browser is waited for.
pub const WAIT: Duration = Duration::from_secs(5 * 60);

/// Why there is no sign-in, for the user.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SignInError {
    /// Something in the config stands against it.
    #[error("{0}")]
    Config(String),
    #[error("{0} cannot be reached: {1}")]
    Unreachable(String, String),
    /// It works without, or takes only a key.
    #[error(
        "{0} says nothing about a way to sign in. If it wants a key, store one with `termos secret \
         set {0}` and name it in the config: key = \"keyring:{0}\""
    )]
    NoWay(String),
    #[error("{0} does not say that it protects sign-ins (PKCE), so TermOS does not sign in there")]
    NoPkce(String),
    /// What the service says of itself does not fit.
    #[error("{0} describes its sign-in in a way that TermOS does not trust: {1}")]
    NotTrusted(String, String),
    #[error(
        "{0} registers no new programs. Make an app there, then set client-id (and client-secret) \
         for it under [agents.mcp.{0}] (docs/agents.md)"
    )]
    NoRegistration(String),
    #[error("{0} did not register TermOS: {1}")]
    NotRegistered(String, String),
    #[error("TermOS cannot wait for the browser: {0}")]
    NoPort(String),
    /// The user said no at the service, or the service did.
    #[error("the sign-in to {0} was refused. The service says: {1}")]
    Refused(String, String),
    #[error("the sign-in to {0} did not work: {1}")]
    Failed(String, String),
    #[error(
        "no answer came in five minutes. If the page does not know TermOS, run `termos mcp logout \
         {0}` first, then sign in again"
    )]
    TimeUp(String),
}

/// What stands in the config against a server, or against a sign-in to it.
/// None of it is secret.
pub fn problem(cfg: &McpServerConfig) -> Option<String> {
    let signs_in = cfg.client_id.is_some()
        || cfg.client_secret.is_some()
        || cfg.callback_port.is_some()
        || !cfg.scopes.is_empty();
    let why = match (&cfg.url, cfg.command.is_empty()) {
        (Some(_), false) => "give either `command` or `url`, not both",
        (None, true) => "needs a `command` or a `url`",
        (None, false) if signs_in => {
            "`client-id`, `client-secret`, `callback-port` and `scopes` are for a server with a \
             `url`"
        }
        _ if cfg.key.is_some() && signs_in => {
            "it has a `key`, so nobody signs in there: take out either `key`, or `client-id`, \
             `client-secret`, `callback-port` and `scopes`"
        }
        _ if cfg.key_scheme.is_some() && cfg.key.is_none() => "`key-scheme` goes with a `key`",
        _ if cfg.client_secret.is_some() && cfg.client_id.is_none() => {
            "`client-secret` goes with a `client-id`"
        }
        _ if !cfg.key_scheme.as_deref().is_none_or(is_word) => {
            "`key-scheme` is one word, such as Token"
        }
        (Some(url), true) if !is_web(url) => "its `url` is no http or https address",
        (Some(_), true) | (None, false) => return None,
    };
    Some(why.to_owned())
}

fn is_word(text: &str) -> bool {
    let fits = |c: char| c.is_ascii_alphanumeric() || "-_.".contains(c);
    !text.is_empty() && text.chars().all(fits)
}

fn is_web(url: &str) -> bool {
    Url::parse(url).is_ok_and(|u| matches!(u.scheme(), "http" | "https"))
}

/// The host of a server's address, for the user.
pub fn host(url: &str) -> Option<String> {
    address::host(url)
}

/// The server's address when the user can sign in there.
pub fn can_sign_in(name: &str, cfg: &McpServerConfig) -> Result<Url, SignInError> {
    let no = |why: String| Err(SignInError::Config(format!("MCP server {name}: {why}")));
    if let Some(why) = problem(cfg) {
        return no(why);
    }
    let Some(url) = &cfg.url else {
        return no("it runs on this computer, and nobody signs in to it".into());
    };
    if cfg.key.is_some() {
        return no("it has a `key`, so nobody signs in there. Take `key` out to sign in".into());
    }
    if !super::tokens::can_keep(name) {
        return no("to sign in, give it a name of at most 40 letters, digits, `-` and `_`".into());
    }
    let url = Url::parse(url).map_err(|e| SignInError::Config(e.to_string()))?;
    if !address::is_private(&url) {
        return no(format!(
            "its address is http, and everybody on the way could read the sign-in ({url})"
        ));
    }
    Ok(url)
}

/// The words of a service for the user: without control characters and what is
/// secret, and not too long.
fn its_words(text: &str, secrets: &Redactor) -> String {
    const MOST: usize = 200;
    let text = secrets.text(text);
    let text: String = text
        .chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .filter(|c| !c.is_control() && !termos_core::redact::unseen(*c))
        .collect();
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match text.char_indices().nth(MOST) {
        Some((at, _)) => format!("{}…", &text[..at]),
        None if text.is_empty() => "(nothing)".into(),
        None => text,
    }
}

/// Why something did not work with a service, in words for the user.
fn why(e: &AuthError, http: &Http, secrets: &Redactor) -> String {
    let words = match (http.trouble(), e) {
        (Some(trouble), _) => trouble,
        // What could not be read is quoted there, and may be a token.
        (None, AuthError::TokenExchangeFailed(e)) if !e.starts_with("Server returned") => {
            "its answer to the request for tokens cannot be read".into()
        }
        (
            None,
            AuthError::TokenExchangeFailed(e)
            | AuthError::TokenRefreshFailed(e)
            | AuthError::RegistrationFailed(e),
        ) => e.clone(),
        (None, e) => e.to_string(),
    };
    its_words(&words, secrets)
}

/// The page of the service where the user signs in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page {
    pub url: String,
    /// Its host, and port.
    pub host: String,
    /// The host has letters of other scripts.
    pub looks_foreign: bool,
    /// TermOS registered there an earlier time, which the service may have
    /// forgotten.
    pub is_known: bool,
}

/// A sign-in that waits for the browser.
pub struct Waiting {
    name: String,
    url: String,
    resource: String,
    endpoints: Endpoints,
    client: Client,
    scopes: Vec<String>,
    manager: AuthorizationManager,
    http: Arc<Http>,
    listener: Listener,
    page: Page,
    state: SecretString,
    secrets: Redactor,
}

impl std::fmt::Debug for Waiting {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Waiting")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

/// Finds out how to sign in to the server `name`, and prepares it. `secret`:
/// that of `client-id`. `earlier`: the sign-in before this one, whose
/// registration is used again (Notion forgets what an older one gave when
/// TermOS registers anew).
pub async fn begin(
    name: &str,
    cfg: &McpServerConfig,
    secret: Option<SecretString>,
    earlier: Option<Entry>,
) -> Result<Waiting, SignInError> {
    let url = can_sign_in(name, cfg)?;
    let mut secrets = Redactor::new();
    secret.iter().for_each(|s| secrets.add(s));
    let handler = Handler::new(name, None);
    let connected = super::connect_http(url.as_str(), &super::Pass::None, handler);
    let challenge = match super::in_time(connected).await {
        Ok(client) => {
            let _ = client.cancel().await;
            None
        }
        Err(Down::SignIn { challenge, .. }) => challenge,
        Err(Down::Failed(why)) => return Err(SignInError::Unreachable(name.into(), why)),
    };
    let http = Arc::new(Http::new(&url, None));
    let doubtful = |why: String| SignInError::NotTrusted(name.to_owned(), why);
    let failed = |e: AuthError| found_nothing(name, &e, &secrets);
    let asks = Arc::clone(&http) as _;
    let manager = AuthorizationManager::new_with_oauth_http_client(url.clone(), asks).await;
    let mut manager = manager.map_err(failed)?;
    let found = manager.resolve_metadata_from_challenge(challenge.as_deref());
    let found = found.await.map_err(failed)?;
    if !found.source.is_discovered() {
        return Err(SignInError::NoWay(name.into()));
    }
    let endpoints = trusted(name, &found.metadata, &http)?;
    // Only the callback's `iss` ties a code to the service when its page is
    // somewhere else. Not many send it.
    let sends_issuer = &found.metadata.additional_fields;
    let sends_issuer = sends_issuer.get("authorization_response_iss_parameter_supported");
    if sends_issuer != Some(&Value::Bool(true)) {
        if !address::belong_together(&endpoints.authorize, &endpoints.issuer) {
            return Err(doubtful(format!(
                "its page is at {}, which has nothing to do with {}",
                address::host(&endpoints.authorize).unwrap_or_default(),
                address::host(&endpoints.issuer).unwrap_or_default(),
            )));
        }
        manager.set_allow_missing_response_issuer(true);
    }
    let register = found.metadata.registration_endpoint.clone();
    manager.set_metadata(found.metadata);
    let mut scopes = cfg.scopes.clone();
    if scopes.is_empty() {
        scopes = manager.select_initial_scopes(&[]).await;
    }
    let rights = scopes;
    let scopes: Vec<&str> = rights.iter().map(String::as_str).collect();

    let port = cfg.callback_port.map(std::num::NonZeroU16::get);
    let known = earlier.filter(|e| {
        cfg.client_id.is_none() && e.client.registered && e.endpoints.issuer == endpoints.issuer
    });
    let known = known.map(|e| e.client).filter(|c| {
        // Another port is another address, and it knows only that one.
        let same_port = port.is_none_or(|p| c.redirect == redirect(p));
        same_port && scopes.iter().all(|s| c.scopes.iter().any(|has| has == s))
    });
    let mut listener = None;
    let mut client = None;
    if let Some(c) = known
        && let Some(p) = port_of(&c.redirect)
        && let Ok(l) = Listener::open(Some(p)).await
    {
        (listener, client) = (Some(l), Some(c));
    }
    let listener = match listener {
        Some(l) => l,
        None => Listener::open(port).await.map_err(SignInError::NoPort)?,
    };
    let redirect = redirect(listener.port);
    let is_known = client.is_some();
    let client = match (client, &cfg.client_id) {
        (Some(c), _) => c,
        (None, Some(id)) => Client {
            id: id.clone(),
            secret,
            redirect: redirect.clone(),
            registered: false,
            scopes: Vec::new(),
        },
        (None, None) => {
            let Some(at) = register else {
                return Err(SignInError::NoRegistration(name.into()));
            };
            let at = Url::parse(&at).ok().filter(|u| http.may_ask(u));
            if at.is_none() {
                return Err(doubtful(
                    "programs would register at no https address".into(),
                ));
            }
            let made = manager.register_client("TermOS", &redirect, &scopes).await;
            let made = made
                .map_err(|e| SignInError::NotRegistered(name.into(), why(&e, &http, &secrets)))?;
            Client {
                id: made.client_id,
                secret: made.client_secret.map(SecretString::from),
                redirect: redirect.clone(),
                registered: true,
                scopes: rights.clone(),
            }
        }
    };
    client.secret.iter().for_each(|s| secrets.add(s));
    let failed = |e: AuthError| doubtful(its_words(&e.to_string(), &secrets));
    manager
        .configure_client(client_config(&client))
        .map_err(failed)?;
    let page = manager.get_authorization_url(&scopes).await;
    let page = page.map_err(failed)?;
    let page = address::to_open(&page).map_err(|e| doubtful(format!("of its page, {e}")))?;
    let said = |key: &str| {
        let mut pairs = page.query_pairs();
        pairs.find(|(k, _)| k == key).map(|(_, v)| v.into_owned())
    };
    let state = said("state").ok_or_else(|| doubtful("its page's address is wrong".into()))?;
    let host = address::host(page.as_str()).unwrap_or_default();
    Ok(Waiting {
        name: name.to_owned(),
        url: cfg.url.clone().unwrap_or_default(),
        resource: said("resource").unwrap_or_else(|| url.to_string()),
        endpoints,
        client,
        scopes: rights,
        manager,
        http,
        listener,
        page: Page {
            looks_foreign: address::looks_foreign(&host),
            is_known,
            url: page.into(),
            host,
        },
        state: state.into(),
        secrets,
    })
}

fn redirect(port: u16) -> String {
    // Services know `localhost` for programs; not all of them 127.0.0.1.
    format!("http://localhost:{port}{}", callback::PATH)
}

fn port_of(redirect: &str) -> Option<u16> {
    Url::parse(redirect).ok()?.port()
}

fn client_config(client: &Client) -> OAuthClientConfig {
    let config = OAuthClientConfig::new(&client.id, &client.redirect);
    match &client.secret {
        Some(s) => config.with_client_secret(s.expose_secret()),
        None => config,
    }
}

fn found_nothing(name: &str, e: &AuthError, secrets: &Redactor) -> SignInError {
    let why = match e {
        AuthError::DiscoveryRequestFailed { source, .. } => {
            return SignInError::Unreachable(name.into(), its_words(&source.to_string(), secrets));
        }
        AuthError::NoAuthorizationSupport => return SignInError::NoWay(name.into()),
        e => e.to_string(),
    };
    SignInError::NotTrusted(name.into(), its_words(&why, secrets))
}

/// What a service publishes about itself, as far as it is needed, when it can
/// be trusted.
fn trusted(
    name: &str,
    said: &AuthorizationMetadata,
    http: &Http,
) -> Result<Endpoints, SignInError> {
    // The specification: clients MUST refuse where it is missing. rmcp
    // only warns.
    let pkce = said.code_challenge_methods_supported.as_deref();
    if !pkce.unwrap_or_default().iter().any(|m| m == "S256") {
        return Err(SignInError::NoPkce(name.into()));
    }
    let doubtful = |why: &str| SignInError::NotTrusted(name.to_owned(), why.to_owned());
    let issuer = said
        .issuer
        .clone()
        .ok_or_else(|| doubtful("it does not say who it is"))?;
    let safe = |url: &str| Url::parse(url).is_ok_and(|u| http.may_ask(&u));
    for (what, url) in [
        ("its page", &said.authorization_endpoint),
        ("the address for its tokens", &said.token_endpoint),
    ] {
        if !safe(url) {
            return Err(doubtful(&format!("{what} is no https address")));
        }
    }
    let more = &said.additional_fields;
    let methods = more.get("token_endpoint_auth_methods_supported");
    let methods = methods.and_then(Value::as_array);
    let has = |m: &str| methods.is_some_and(|all| all.iter().any(|v| v == m));
    let revoke = more.get("revocation_endpoint").and_then(Value::as_str);
    Ok(Endpoints {
        issuer,
        authorize: said.authorization_endpoint.clone(),
        token: said.token_endpoint.clone(),
        revoke: revoke.filter(|u| safe(u)).map(str::to_owned),
        secret_in_body: has("client_secret_post") && !has("client_secret_basic"),
    })
}

impl Waiting {
    pub fn page(&self) -> &Page {
        &self.page
    }

    /// Waits for the browser, or for the address it ended at, which the user
    /// pastes; `say` tells them what was wrong with what they pasted.
    pub async fn finish(
        self,
        pasted: &mut mpsc::Receiver<SecretString>,
        mut say: impl FnMut(&str),
    ) -> Result<Entry, SignInError> {
        let Self {
            name,
            url,
            resource,
            endpoints,
            client,
            scopes,
            manager,
            http,
            listener,
            state,
            mut secrets,
            ..
        } = self;
        let browser = listener.answer(state.clone());
        tokio::pin!(browser);
        let until = tokio::time::sleep(WAIT);
        tokio::pin!(until);
        let answer = loop {
            tokio::select! {
                Some(a) = &mut browser => break a,
                Some(text) = pasted.recv() => {
                    if text.expose_secret().trim().is_empty() {
                        continue;
                    }
                    match callback::parse(text.expose_secret()) {
                        Ok(a) if callback::is_the_answer(&a, &state) => break a,
                        Ok(_) => say("That address belongs to another sign-in."),
                        Err(e) => say(&format!(
                            "{e}. Paste the whole address at which the browser ended."
                        )),
                    }
                }
                () = &mut until => return Err(SignInError::TimeUp(name)),
            }
        };
        let code = match answer.answer {
            Answer::Code(code) => code,
            Answer::Refused { error, about } => {
                let words = about.map_or(error.clone(), |a| format!("{a} ({error})"));
                return Err(SignInError::Refused(name, its_words(&words, &secrets)));
            }
        };
        secrets.add(&code);
        let exchange = manager.exchange_code_for_token_with_issuer(
            code.expose_secret(),
            state.expose_secret(),
            answer.issuer.as_deref(),
        );
        let given = exchange.await.map_err(|e| match e {
            AuthError::AuthorizationServerMismatch { .. }
            | AuthError::AuthorizationServerMissingIssuer { .. } => SignInError::NotTrusted(
                name.clone(),
                "the answer does not come from the service that was asked".into(),
            ),
            e => SignInError::Failed(name.clone(), why(&e, &http, &secrets)),
        })?;
        Ok(Entry {
            url,
            resource,
            endpoints,
            client,
            scopes,
            tokens: taken(&given).map_err(|why| SignInError::Failed(name, why))?,
        })
    }
}

/// rmcp's tokens as TermOS keeps them, when they can be used.
fn taken(given: &OAuthTokenResponse) -> Result<Tokens, String> {
    // Its type's own functions are in a trait of another crate.
    let v = serde_json::to_value(given).unwrap_or_default();
    let text = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_owned);
    let lasts = v.get("expires_in").and_then(Value::as_u64);
    let access = SecretString::from(text("access_token").unwrap_or_default());
    // What a header can have in it.
    let mut letters = access.expose_secret().chars();
    if access.expose_secret().is_empty() || !letters.all(|c| c.is_ascii_graphic()) {
        return Err("the service gave no token that can be used".into());
    }
    Ok(Tokens {
        access,
        refresh: text("refresh_token").map(SecretString::from),
        // Some last only a minute.
        until: lasts.map(|s| now().saturating_add(s - (s / 2).min(30))),
    })
}

/// Why a sign-in was not renewed.
#[derive(Debug)]
pub(super) enum NotRenewed {
    /// The service does not take it any more: only the user can go on.
    Ended,
    /// The same, and it does not know TermOS any more either: who signs in
    /// has to register anew.
    Unknown,
    /// Perhaps later.
    Failed(String),
}

/// New tokens for the old ones. The renewal token can be used up by this, so
/// what comes back has to be stored whatever else happens.
pub(super) async fn renew(entry: &Entry) -> Result<Tokens, NotRenewed> {
    use rmcp::transport::auth::{CredentialStore as _, InMemoryCredentialStore, StoredCredentials};
    let failed = |e: String| NotRenewed::Failed(e);
    let Some(refresh) = &entry.tokens.refresh else {
        return Err(NotRenewed::Ended);
    };
    let mut secrets = Redactor::new();
    secrets.add(refresh);
    secrets.add(&entry.tokens.access);
    entry.client.secret.iter().for_each(|s| secrets.add(s));
    let url = Url::parse(&entry.url).map_err(|e| failed(e.to_string()))?;
    let http = Arc::new(Http::new(&url, Some(entry.resource.clone())));
    let words = |e: &AuthError| failed(why(e, &http, &secrets));
    let mut manager = AuthorizationManager::new_with_oauth_http_client(url, Arc::clone(&http) as _)
        .await
        .map_err(|e| words(&e))?;
    let mut service = AuthorizationMetadata::default();
    service.issuer = Some(entry.endpoints.issuer.clone());
    service
        .authorization_endpoint
        .clone_from(&entry.endpoints.authorize);
    service.token_endpoint.clone_from(&entry.endpoints.token);
    if entry.endpoints.secret_in_body {
        service.additional_fields.insert(
            "token_endpoint_auth_methods_supported".into(),
            json!(["client_secret_post"]),
        );
    }
    manager.set_metadata(service);
    manager
        .configure_client(client_config(&entry.client))
        .map_err(|e| words(&e))?;
    let old = json!({
        "access_token": entry.tokens.access.expose_secret(),
        "token_type": "bearer",
        "refresh_token": refresh.expose_secret(),
    });
    let old: OAuthTokenResponse = serde_json::from_value(old).map_err(|e| failed(e.to_string()))?;
    let old = StoredCredentials::new(entry.client.id.clone(), Some(old), Vec::new(), None)
        .with_issuer(Some(entry.endpoints.issuer.clone()));
    let store = InMemoryCredentialStore::new();
    store.save(old).await.map_err(|e| words(&e))?;
    manager.set_credential_store(store);
    match manager.refresh_token().await {
        Ok(new) => taken(&new).map_err(failed),
        Err(_) if http.knows_no_client() => Err(NotRenewed::Unknown),
        Err(AuthError::TokenRefreshRejected(_) | AuthError::AuthorizationRequired) => {
            Err(NotRenewed::Ended)
        }
        Err(e) => Err(words(&e)),
    }
}

/// Tells the service that the tokens are not used any more, where it has an
/// address for that. `Ok(false)`: it has none.
pub async fn revoke(entry: &Entry) -> Result<bool, String> {
    let Some(at) = &entry.endpoints.revoke else {
        return Ok(false);
    };
    let url = Url::parse(at).map_err(|e| e.to_string())?;
    let server = Url::parse(&entry.url).map_err(|e| e.to_string())?;
    if !Http::new(&server, None).may_ask(&url) {
        return Err("its address for that is no https address".into());
    }
    let client = super::http::client(&url)?;
    // The renewal token first: with it many services end the others, too.
    let refresh = entry.tokens.refresh.as_ref().map(|t| (t, "refresh_token"));
    let access = (&entry.tokens.access, "access_token");
    let mut outcome = Err(String::new());
    for (token, kind) in refresh.into_iter().chain([access]) {
        let sent = without(token, kind, entry, client, &url).await;
        // One of them is enough: not all take both.
        outcome = outcome.or(sent);
    }
    outcome.map(|()| true)
}

async fn without(
    token: &SecretString,
    kind: &str,
    entry: &Entry,
    client: &reqwest::Client,
    at: &Url,
) -> Result<(), String> {
    let mut form = vec![("token", token.expose_secret()), ("token_type_hint", kind)];
    let mut request = client.post(at.clone());
    match &entry.client.secret {
        Some(s) if !entry.endpoints.secret_in_body => {
            request = request.basic_auth(&entry.client.id, Some(s.expose_secret()));
        }
        secret => {
            form.push(("client_id", &entry.client.id));
            form.extend(secret.iter().map(|s| ("client_secret", s.expose_secret())));
        }
    }
    let mut body = at.clone();
    body.set_query(None);
    body.query_pairs_mut().extend_pairs(form);
    let kind = "application/x-www-form-urlencoded";
    let request = request
        .header(http::header::CONTENT_TYPE, kind)
        .body(body.query().unwrap_or_default().to_owned());
    let answer = request.send().await;
    let answer = answer.map_err(|e| crate::provider::http::network(&e.without_url()).message)?;
    if answer.status().is_success() {
        Ok(())
    } else {
        Err(format!("the service answered {}", answer.status()))
    }
}

/// Reads what a service published, and what it answered to a request for
/// tokens (for the fuzzer).
#[doc(hidden)]
pub fn fuzz(service: &str, tokens: &str) {
    let server = Url::parse("https://mcp.example.com/mcp");
    let http = server.map(|u| Http::new(&u, None));
    if let (Ok(http), Ok(said)) = (http, serde_json::from_str(service))
        && let Ok(e) = trusted("x", &said, &http)
    {
        for url in [&e.authorize, &e.token].into_iter().chain(&e.revoke) {
            let url = Url::parse(url).expect("an address, as it was checked");
            assert!(url.scheme() == "https" && !address::is_loopback(&url));
        }
        assert!(!e.issuer.is_empty() || said.issuer.is_some());
    }
    let refusal = super::http::refused(tokens.as_bytes());
    if let Ok(given) = serde_json::from_str::<OAuthTokenResponse>(tokens) {
        // What has a token in it is no refusal.
        assert!(refusal.is_none());
        let _ = taken(&given);
    }
    let words = its_words(tokens, &Redactor::new());
    assert!(!words.contains(char::is_control) && words.chars().count() <= 201);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(text: &str) -> McpServerConfig {
        let text = format!("[agents.mcp.x]\n{text}\n");
        let path = std::path::Path::new("config.toml");
        let config = termos_core::config::Config::parse(&text, path).expect("parses");
        config.agents.mcp["x"].clone()
    }

    #[test]
    fn what_does_not_go_together_is_said() {
        for good in [
            "command = [\"srv\"]",
            "url = \"http://box:1/mcp\"",
            "url = \"https://x/mcp\"\nkey = \"keyring:k\"\nkey-scheme = \"Sentry-Bearer\"",
            "url = \"https://x/mcp\"\nclient-id = \"a\"\nclient-secret = \"keyring:s\"\n\
             callback-port = 3118\nscopes = [\"read\"]",
        ] {
            assert_eq!(problem(&cfg(good)), None, "{good}");
        }
        for (bad, why) in [
            ("", "needs a `command`"),
            ("command = [\"srv\"]\nurl = \"https://x\"", "not both"),
            ("command = [\"srv\"]\nscopes = [\"a\"]", "with a `url`"),
            (
                "url = \"https://x\"\nkey = \"keyring:k\"\nclient-id = \"a\"",
                "take out either",
            ),
            (
                "url = \"https://x\"\nkey = \"keyring:k\"\nscopes = [\"a\"]",
                "take out either",
            ),
            (
                "url = \"https://x\"\nclient-secret = \"keyring:s\"",
                "goes with a `client-id`",
            ),
            (
                "url = \"https://x\"\nkey-scheme = \"T\"",
                "goes with a `key`",
            ),
            (
                "url = \"https://x\"\nkey = \"keyring:k\"\nkey-scheme = \"a: b\"",
                "one word",
            ),
            ("url = \"ftp://x\"", "no http"),
            ("url = \"mcp.example.com\"", "no http"),
        ] {
            let said = problem(&cfg(bad)).unwrap_or_default();
            assert!(said.contains(why), "{bad}: {said}");
        }
    }

    #[test]
    fn nobody_signs_in_in_the_clear_or_where_there_is_a_key() {
        let can = |name: &str, text: &str| can_sign_in(name, &cfg(text)).map_err(|e| e.to_string());
        let url = "url = \"https://mcp.example.com/mcp\"";
        assert!(can("linear", url).is_ok());
        assert!(can("linear", "url = \"http://localhost:1/mcp\"").is_ok());
        for (name, text, why) in [
            ("linear", "url = \"http://mcp.example.com/mcp\"", "http"),
            ("linear", "command = [\"srv\"]", "runs on this computer"),
            ("a.b", url, "at most 40"),
            (
                "linear",
                "url = \"https://x\"\nkey = \"keyring:k\"",
                "has a `key`",
            ),
        ] {
            let said = can(name, text).expect_err(text);
            assert!(said.contains(why), "{said}");
        }
    }

    #[test]
    fn a_token_is_renewed_a_little_before_it_ends() {
        for (lasts, used) in [(3600, 3570), (40, 20), (1, 1), (0, 0)] {
            let given = json!({"access_token": "a", "token_type": "user", "expires_in": lasts});
            let before = now();
            let given = taken(&serde_json::from_value(given).expect("tokens"));
            let given = given.expect("a good one");
            let until = given.until.expect("an end");
            assert!((before + used..=now() + used).contains(&until), "{lasts}");
        }
    }

    /// Such a one would be kept as a sign-in, and no request could be made.
    #[test]
    fn a_token_that_no_header_takes_is_none() {
        for access in ["", "a\nb", "a b", "\u{e9}"] {
            let given = json!({"access_token": access, "token_type": "bearer"});
            let given = taken(&serde_json::from_value(given).expect("tokens"));
            assert!(given.is_err(), "{access:?}");
        }
    }

    #[test]
    fn a_services_words_are_cut_masked_and_plain() {
        let mut secrets = Redactor::new();
        secrets.add(&SecretString::from("code-canary-1".to_owned()));
        let said = its_words("no\u{1b}[2J\n code-canary-1\u{202e} is\tused", &secrets);
        assert_eq!(said, "no[2J [redacted] is used");
        assert_eq!(its_words("\n", &secrets), "(nothing)");
        let long = its_words(&"é".repeat(500), &secrets);
        assert_eq!(long.chars().count(), 201);
    }
}
