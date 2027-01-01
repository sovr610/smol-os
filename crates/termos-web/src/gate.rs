// SPDX-License-Identifier: GPL-3.0-or-later
//! The listeners, and what a request gets (D-184).
//!
//! - One on this computer's own address, without TLS: what stands in front of
//!   it (a private network's proxy, an SSH tunnel, a web server) has that.
//! - With `home-network`, one for devices at home, with TermOS's certificate.
//!   Who comes from anywhere else is not answered.
//!
//! The page itself is no secret: everybody gets it, and it holds nothing.
//! What it asks for needs the cookie of a device that signed in.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use bytes::Bytes;
use http::header::{self, HeaderMap, HeaderValue};
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt as _, Full, Limited};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use serde::Deserialize;
use serde_json::{Value, json};
use termos_core::agents::Agents;
use termos_core::app::AppWaker;
use termos_core::config::WebConfig;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
#[cfg(feature = "tls")]
use tokio::net::TcpStream;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, watch};
use tokio::task::AbortHandle;

use crate::auth::{AuthError, Device, Doors, Link, Rights, Secret};
use crate::keys::Keys;
use crate::push::Subscription;
use crate::{Desk, names};

/// How many connections there can be at once to each of the two listeners: who
/// fills the one at home does not shut the other.
const MAX_CONNECTIONS: usize = 64;
/// How many of them from one address at home.
const MAX_EACH: usize = 12;
/// How long a connection lasts that is no open page: a browser makes another.
const MAX_LIFE: Duration = Duration::from_mins(1);
/// Where the page's key comes in (`auth::Pair`).
const KEY: &str = "x-termos-key";
/// The longest a body of a request may be.
const MAX_BODY: usize = 16 * 1024;
/// How long somebody may take to say what they want.
const PATIENCE: Duration = Duration::from_secs(10);

const PAGE: &str = include_str!("page/index.html");
const SCRIPT: &str = include_str!("page/app.js");
const STYLE: &str = include_str!("page/app.css");
const WORKER: &str = include_str!("page/worker.js");
const MANIFEST: &str = include_str!("page/manifest.json");
const ICON_SMALL: &[u8] = include_bytes!("page/icon-192.png");
const ICON: &[u8] = include_bytes!("page/icon-512.png");

/// What the page may load and do: its own files, and its own server.
const POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'self'; \
    img-src 'self' blob:; connect-src 'self'; manifest-src 'self'; worker-src 'self'; \
    base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// How a listener stands.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Listens {
    #[default]
    Off,
    On(u16),
    Failed(String),
}

/// What the window shows.
#[derive(Debug, Clone, Default)]
pub struct View {
    pub config: WebConfig,
    pub here: Listens,
    pub home: Listens,
    pub fingerprint: Option<String>,
    pub devices: Vec<(Device, usize)>,
    pub links: Vec<(Link, usize)>,
}

/// Whose page is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Who {
    Device(u64),
    Link(u64),
}

#[derive(Default)]
struct Listeners {
    here: Listens,
    home: Listens,
    tasks: Vec<AbortHandle>,
}

pub(crate) struct Inner {
    keys_file: PathBuf,
    pub(crate) agents: Agents,
    pub(crate) doors: Mutex<Doors>,
    keys: Mutex<Option<Arc<Keys>>>,
    pub(crate) config: Mutex<WebConfig>,
    desk: Mutex<Option<(Arc<dyn Desk>, tokio::runtime::Handle)>>,
    listeners: Mutex<Listeners>,
    /// Counts what changed about devices, links and listeners: who has a page
    /// open looks whether they still may.
    pub(crate) changed: watch::Sender<u64>,
    pub(crate) open: Mutex<BTreeMap<Who, usize>>,
    /// Windows that show this.
    wakers: Mutex<Vec<Weak<AppWaker>>>,
    /// Who is connected at home, by address.
    at_home: Mutex<BTreeMap<IpAddr, usize>>,
    /// Counts how often what listens was another: who came in before goes.
    pub(crate) opened: watch::Sender<u64>,
    /// The agents changed, or who wants to hear of them.
    pub(crate) news: Notify,
}

/// TermOS in a browser. Clones are the same one.
#[derive(Clone)]
pub struct Web(pub(crate) Arc<Inner>);

impl std::fmt::Debug for Web {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Web(..)")
    }
}

impl Web {
    /// For the server `name`; what it keeps is in `dir`. Nothing listens yet.
    pub fn new(dir: PathBuf, name: &str, agents: Agents) -> Self {
        Self(Arc::new(Inner {
            keys_file: dir.join(format!("{name}.keys.json")),
            agents,
            doors: Mutex::new(Doors::open(dir.join(format!("{name}.devices.json")))),
            keys: Mutex::new(None),
            config: Mutex::new(WebConfig::default()),
            desk: Mutex::new(None),
            listeners: Mutex::new(Listeners::default()),
            changed: watch::Sender::new(0),
            open: Mutex::new(BTreeMap::new()),
            wakers: Mutex::new(Vec::new()),
            at_home: Mutex::new(BTreeMap::new()),
            opened: watch::Sender::new(0),
            news: Notify::new(),
        }))
    }

    /// Joins it to the server, whose runtime is `handle`.
    pub fn join(&self, desk: Arc<dyn Desk>, handle: tokio::runtime::Handle) {
        handle.spawn(crate::alerts::run(Arc::clone(&self.0)));
        *lock(&self.0.desk) = Some((desk, handle));
    }

    /// The settings as they are now: what listens follows them.
    pub fn apply(&self, config: &WebConfig) {
        let inner = &self.0;
        let listens = |c: &WebConfig| (c.enabled, c.port, c.home_network.then_some(c.home_port));
        let old = std::mem::replace(&mut *lock(&inner.config), config.clone());
        let failed = {
            let l = lock(&inner.listeners);
            matches!(l.here, Listens::Failed(_)) || matches!(l.home, Listens::Failed(_))
        };
        if listens(&old) != listens(config) || failed {
            inner.listen(config);
        }
        inner.change();
    }

    pub fn view(&self) -> View {
        let inner = &self.0;
        let open = lock(&inner.open).clone();
        let now = |w: Who| open.get(&w).copied().unwrap_or(0);
        let (devices, links) = {
            let doors = lock(&inner.doors);
            (doors.devices(), doors.links())
        };
        let listeners = lock(&inner.listeners);
        View {
            config: lock(&inner.config).clone(),
            here: listeners.here.clone(),
            home: listeners.home.clone(),
            fingerprint: lock(&inner.keys).as_ref().map(|k| k.fingerprint.clone()),
            devices: devices
                .into_iter()
                .map(|d| (d.clone(), now(Who::Device(d.id))))
                .collect(),
            links: links
                .into_iter()
                .map(|l| (l.clone(), now(Who::Link(l.id))))
                .collect(),
        }
    }

    /// `waker` is woken whenever [`Web::view`] is another one, for as long as
    /// somebody has it.
    pub fn on_change(&self, waker: &Arc<AppWaker>) {
        lock(&self.0.wakers).push(Arc::downgrade(waker));
    }

    pub fn new_code(&self, rights: Rights) -> Result<Secret, AuthError> {
        lock(&self.0.doors).new_code(rights)
    }

    /// Until when the open code can be used.
    pub fn code_until(&self) -> Option<std::time::Instant> {
        lock(&self.0.doors).code_until()
    }

    pub fn forget_code(&self) {
        lock(&self.0.doors).forget_code();
    }

    pub fn sign_out(&self, id: u64) -> Result<(), AuthError> {
        let out = lock(&self.0.doors).sign_out(id);
        self.0.change();
        out
    }

    pub fn set_rights(&self, id: u64, rights: Rights) -> Result<(), AuthError> {
        let out = lock(&self.0.doors).set_rights(id, rights);
        self.0.change();
        out
    }

    pub fn new_link(&self, session: &str, lasts: Duration) -> Result<Secret, AuthError> {
        let (id, secret) = lock(&self.0.doors).new_link(session, lasts)?;
        // For this session, not for the next one of its name.
        if let Some((desk, handle)) = lock(&self.0.desk).clone() {
            let (inner, name) = (Arc::clone(&self.0), session.to_owned());
            handle.spawn(async move {
                let all = desk.sessions().await;
                let there = all.into_iter().find(|(_, n)| *n == name);
                lock(&inner.doors).link_is_for(id, there.map(|(id, _)| id));
                inner.change();
            });
        }
        self.0.change();
        Ok(secret)
    }

    pub fn end_link(&self, id: u64) {
        lock(&self.0.doors).end_link(id);
        self.0.change();
    }
}

impl Inner {
    /// Something about devices, links or listeners is new.
    pub(crate) fn change(&self) {
        self.changed.send_modify(|n| *n = n.wrapping_add(1));
        self.news.notify_one();
        self.tell_windows();
    }

    fn tell_windows(&self) {
        let wakers: Vec<Arc<AppWaker>> = {
            let mut all = lock(&self.wakers);
            all.retain(|w| w.strong_count() > 0);
            all.iter().filter_map(Weak::upgrade).collect()
        };
        for w in wakers {
            w.wake();
        }
    }

    /// A page was opened or closed.
    pub(crate) fn count(&self, who: Who, more: bool) {
        {
            let mut open = lock(&self.open);
            let n = open.entry(who).or_default();
            *n = if more { *n + 1 } else { n.saturating_sub(1) };
            open.retain(|_, n| *n > 0);
        }
        self.tell_windows();
    }

    pub(crate) fn desk(&self) -> Option<Arc<dyn Desk>> {
        lock(&self.desk).as_ref().map(|(d, _)| Arc::clone(d))
    }

    pub(crate) fn keys(&self) -> Result<Arc<Keys>, String> {
        let mut keys = lock(&self.keys);
        if let Some(k) = &*keys {
            return Ok(Arc::clone(k));
        }
        let made = Arc::new(Keys::open(&self.keys_file)?);
        *keys = Some(Arc::clone(&made));
        Ok(made)
    }

    fn listen(self: &Arc<Self>, config: &WebConfig) {
        let Some((_, handle)) = lock(&self.desk).clone() else {
            return;
        };
        let mut l = lock(&self.listeners);
        for t in l.tasks.drain(..) {
            t.abort();
        }
        self.opened.send_modify(|n| *n = n.wrapping_add(1));
        (l.here, l.home) = (Listens::Off, Listens::Off);
        if !config.enabled {
            return;
        }
        let _in = handle.enter();
        let mut open = |ip: Ipv4Addr, port: u16, keys: Option<Arc<Keys>>| -> Listens {
            let bound = std::net::TcpListener::bind((ip, port)).and_then(|s| {
                s.set_nonblocking(true)?;
                let port = s.local_addr()?.port();
                Ok((TcpListener::from_std(s)?, port))
            });
            match bound {
                Ok((s, port)) => {
                    tracing::info!("the page for browsers is on port {port} of {ip}");
                    let task = handle.spawn(accept(Arc::clone(self), s, keys));
                    l.tasks.push(task.abort_handle());
                    Listens::On(port)
                }
                Err(e) => {
                    tracing::warn!("cannot listen on port {port} of {ip}: {e}");
                    Listens::Failed(format!("port {port}: {e}"))
                }
            }
        };
        let here = open(Ipv4Addr::LOCALHOST, config.port, None);
        let home = if config.home_network {
            match self.keys() {
                Ok(k) => open(Ipv4Addr::UNSPECIFIED, config.home_port, Some(k)),
                Err(e) => Listens::Failed(format!("no certificate: {e}")),
            }
        } else {
            Listens::Off
        };
        (l.here, l.home) = (here, home);
    }

    /// The cookie is of this port: browsers do not tell ports apart.
    fn cookie(&self) -> String {
        format!("termos-{}", lock(&self.config).port)
    }

    /// What the cookie of a request says.
    pub(crate) fn cookie_of(&self, headers: &HeaderMap) -> Option<String> {
        let name = self.cookie();
        headers
            .get_all(header::COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(';'))
            .find_map(|c| c.trim().strip_prefix(name.as_str())?.strip_prefix('='))
            .map(str::to_owned)
    }

    /// The device this request comes from.
    fn device(&self, headers: &HeaderMap) -> Option<Device> {
        let cookie = self.cookie_of(headers)?;
        let key = headers.get(KEY)?.to_str().ok()?;
        lock(&self.doors).device(&cookie, key).cloned()
    }
}

/// A place among the connections, for as long as somebody has it.
pub(crate) struct Place {
    _permit: OwnedSemaphorePermit,
    at_home: Option<(Arc<Inner>, IpAddr)>,
}

impl Place {
    fn take(inner: &Arc<Inner>, all: &Arc<Semaphore>, home: Option<IpAddr>) -> Option<Self> {
        let permit = Arc::clone(all).try_acquire_owned().ok()?;
        if let Some(ip) = home {
            let mut there = lock(&inner.at_home);
            let n = there.entry(ip).or_default();
            if *n >= MAX_EACH {
                return None;
            }
            *n += 1;
        }
        Some(Self {
            _permit: permit,
            at_home: home.map(|ip| (Arc::clone(inner), ip)),
        })
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        if let Some((inner, ip)) = &self.at_home {
            let mut there = lock(&inner.at_home);
            if let Some(n) = there.get_mut(ip) {
                *n = n.saturating_sub(1);
            }
            there.retain(|_, n| *n > 0);
        }
    }
}

async fn accept(inner: Arc<Inner>, listener: TcpListener, keys: Option<Arc<Keys>>) {
    let all = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(x) => x,
            Err(e) => {
                // Out of file descriptors, say: not again at once.
                tracing::warn!("a browser could not connect: {e}");
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        };
        if keys.is_some() && !names::is_at_home(peer.ip()) {
            continue;
        }
        let ip = peer.ip();
        let Some(place) = Place::take(&inner, &all, keys.is_some().then_some(ip)) else {
            continue;
        };
        let _ = stream.set_nodelay(true);
        let (inner, keys) = (Arc::clone(&inner), keys.clone());
        tokio::spawn(async move {
            match keys {
                None => serve(inner, stream, ip, false, place).await,
                #[cfg(feature = "tls")]
                Some(keys) => {
                    if let Some(stream) = shake(&keys, stream).await {
                        serve(inner, stream, ip, true, place).await;
                    }
                }
                #[cfg(not(feature = "tls"))]
                Some(_) => drop((stream, place)),
            }
        });
    }
}

#[cfg(feature = "tls")]
async fn shake(
    keys: &Keys,
    stream: TcpStream,
) -> Option<tokio_rustls::server::TlsStream<TcpStream>> {
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::clone(&keys.tls));
    let shaken = tokio::time::timeout(PATIENCE, acceptor.accept(stream)).await;
    shaken.ok()?.ok()
}

async fn serve<S>(inner: Arc<Inner>, stream: S, from: IpAddr, tls: bool, place: Place)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let mut opened = inner.opened.subscribe();
    // An open page goes on with it.
    let place = Arc::new(place);
    let service = service_fn(move |req| {
        let (inner, place) = (Arc::clone(&inner), Arc::clone(&place));
        async move { Ok::<_, Infallible>(answer(&inner, req, from, tls, place).await) }
    });
    let served = hyper::server::conn::http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(PATIENCE)
        .max_buf_size(64 * 1024)
        .serve_connection(TokioIo::new(stream), service)
        .with_upgrades();
    tokio::select! {
        _ = served => {}
        _ = opened.changed() => {}
        () = tokio::time::sleep(MAX_LIFE) => {}
    }
}

type Reply = Response<Full<Bytes>>;

fn reply(status: StatusCode, kind: &'static str, body: impl Into<Bytes>) -> Reply {
    let mut r = Response::new(Full::new(body.into()));
    *r.status_mut() = status;
    let h = r.headers_mut();
    let mut set = |k: header::HeaderName, v: &'static str| {
        h.insert(k, HeaderValue::from_static(v));
    };
    set(header::CONTENT_TYPE, kind);
    set(header::CONTENT_SECURITY_POLICY, POLICY);
    set(header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    set(header::REFERRER_POLICY, "no-referrer");
    set(header::CACHE_CONTROL, "no-cache");
    r
}

fn says(status: StatusCode, v: &Value) -> Reply {
    reply(status, "application/json", v.to_string())
}

fn refuses(status: StatusCode, why: &str) -> Reply {
    says(status, &json!({ "error": why }))
}

fn file(path: &str) -> Option<Reply> {
    let (kind, body): (_, Bytes) = match path {
        "/" => ("text/html; charset=utf-8", PAGE.into()),
        "/app.js" => ("text/javascript; charset=utf-8", SCRIPT.into()),
        "/app.css" => ("text/css; charset=utf-8", STYLE.into()),
        "/worker.js" => ("text/javascript; charset=utf-8", WORKER.into()),
        "/manifest.json" => ("application/manifest+json", MANIFEST.into()),
        "/icon-192.png" => ("image/png", Bytes::from_static(ICON_SMALL)),
        "/icon-512.png" => ("image/png", Bytes::from_static(ICON)),
        _ => return None,
    };
    Some(reply(StatusCode::OK, kind, body))
}

async fn answer(
    inner: &Arc<Inner>,
    req: Request<Incoming>,
    from: IpAddr,
    tls: bool,
    place: Arc<Place>,
) -> Reply {
    let header = |name: header::HeaderName| {
        let v = req.headers().get(name)?.to_str().ok()?;
        Some(v.to_owned())
    };
    let host = header(header::HOST).unwrap_or_default();
    let ours = lock(&inner.config).names.clone();
    if !names::is_ours(&host, &ours) {
        return refuses(
            StatusCode::MISDIRECTED_REQUEST,
            "TermOS does not go by this name here ([web] names)",
        );
    }
    let path = req.uri().path().to_owned();
    if req.method() == Method::GET {
        if let Some(r) = file(&path) {
            return r;
        }
        if path == "/api/me" {
            return me(inner, req.headers()).await;
        }
    }
    // The rest changes something, or opens the screen.
    let origin = header(header::ORIGIN);
    let secure = origin.as_deref().is_some_and(|o| o.starts_with("https://"));
    if (tls && !secure) || !names::is_same_origin(origin.as_deref(), &host, &ours) {
        return refuses(
            StatusCode::FORBIDDEN,
            "this did not come from TermOS's page",
        );
    }
    match (req.method(), path.as_str()) {
        (&Method::GET, "/live") => crate::live::upgrade(inner, req, place),
        (&Method::POST, "/api/sign-in") => sign_in(inner, req, from, secure).await,
        (&Method::POST, "/api/sign-out") => {
            if let Some(d) = inner.device(req.headers()) {
                let _ = lock(&inner.doors).sign_out(d.id);
                inner.change();
            }
            let mut r = says(StatusCode::OK, &json!({}));
            set_cookie(&mut r, &inner.cookie(), "", 0, secure);
            r
        }
        (&Method::POST, "/api/alerts") => alerts(inner, req).await,
        (_, "/live" | "/api/me" | "/api/sign-in" | "/api/sign-out" | "/api/alerts") => {
            refuses(StatusCode::METHOD_NOT_ALLOWED, "not that way")
        }
        _ => refuses(StatusCode::NOT_FOUND, "there is nothing here"),
    }
}

/// Who the page belongs to, and what it can show.
async fn me(inner: &Arc<Inner>, headers: &HeaderMap) -> Reply {
    let Some(d) = inner.device(headers) else {
        return says(StatusCode::OK, &json!({ "in": false }));
    };
    let sessions = match inner.desk() {
        Some(desk) => desk.sessions().await,
        None => Vec::new(),
    };
    let sessions: Vec<String> = sessions.into_iter().map(|(_, name)| name).collect();
    #[cfg(feature = "tls")]
    let signer = inner.keys().ok().map(|k| k.signer.public());
    #[cfg(not(feature = "tls"))]
    let signer = Value::Null;
    let v = json!({
        "in": true,
        "name": d.name,
        "rights": d.rights,
        "until": d.until,
        "alerts": d.push.is_some(),
        "signer": signer,
        "sessions": sessions,
    });
    says(StatusCode::OK, &v)
}

async fn body<T: serde::de::DeserializeOwned>(req: Request<Incoming>) -> Option<T> {
    let read = Limited::new(req.into_body(), MAX_BODY).collect();
    let all = tokio::time::timeout(PATIENCE, read).await.ok()?.ok()?;
    serde_json::from_slice(&all.to_bytes()).ok()
}

fn set_cookie(r: &mut Reply, name: &str, value: &str, seconds: u64, secure: bool) {
    let secure = if secure { "; Secure" } else { "" };
    let text =
        format!("{name}={value}; Path=/; HttpOnly; SameSite=Strict; Max-Age={seconds}{secure}");
    if let Ok(v) = HeaderValue::from_str(&text) {
        r.headers_mut().insert(header::SET_COOKIE, v);
    }
}

async fn sign_in(inner: &Arc<Inner>, req: Request<Incoming>, from: IpAddr, secure: bool) -> Reply {
    #[derive(Deserialize)]
    struct Ask {
        code: String,
    }
    let agent = req.headers().get(header::USER_AGENT);
    let name = names::device_name(agent.and_then(|v| v.to_str().ok()).unwrap_or_default());
    let Some(ask) = body::<Ask>(req).await else {
        return refuses(StatusCode::BAD_REQUEST, "this is not a code");
    };
    let days = lock(&inner.config).days;
    let signed = lock(&inner.doors).sign_in(&ask.code, from, &name, days);
    inner.change();
    match signed {
        Ok((device, pair)) => {
            tracing::info!("device {} signed in: {:?}", device.id, device.rights);
            if let Some(desk) = inner.desk() {
                desk.say(format!(
                    "{} signed in and may {}",
                    device.name,
                    match device.rights {
                        Rights::All => "do everything",
                        r => r.words(),
                    }
                ));
            }
            let mut r = says(StatusCode::OK, &json!({ "key": pair.key.expose() }));
            let seconds = u64::from(days) * 24 * 60 * 60;
            set_cookie(
                &mut r,
                &inner.cookie(),
                pair.cookie.expose(),
                seconds,
                secure,
            );
            r
        }
        Err(e) => refuses(StatusCode::FORBIDDEN, &e.to_string()),
    }
}

/// A device wants notifications from now on, or none any more.
async fn alerts(inner: &Arc<Inner>, req: Request<Incoming>) -> Reply {
    #[derive(Deserialize)]
    struct Ask {
        endpoint: String,
        p256dh: String,
        auth: String,
    }
    let Some(d) = inner.device(req.headers()) else {
        return refuses(StatusCode::UNAUTHORIZED, "this device is not signed in");
    };
    if !d.rights.sees_agents() {
        return refuses(StatusCode::FORBIDDEN, "this device may only look");
    }
    let Some(ask) = body::<Option<Ask>>(req).await else {
        return refuses(StatusCode::BAD_REQUEST, "this is not understood");
    };
    let push = match ask.map(|a| Subscription::new(&a.endpoint, &a.p256dh, &a.auth)) {
        Some(Err(e)) => return refuses(StatusCode::BAD_REQUEST, &e.to_string()),
        Some(Ok(s)) => Some(s),
        None => None,
    };
    let kept = lock(&inner.doors).set_push(d.id, push);
    inner.change();
    match kept {
        Ok(()) => says(StatusCode::OK, &json!({})),
        Err(e) => refuses(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

/// Where a page of this computer can be opened at home.
pub(crate) fn home_url(port: u16) -> Option<String> {
    let ip: IpAddr = names::home_address()?;
    Some(format!("https://{}", SocketAddr::new(ip, port)))
}
