// SPDX-License-Identifier: GPL-3.0-or-later
//! `termos models serve`: one OpenAI-compatible endpoint in front of every
//! local model (D-021, D-068, D-148).
//!
//! - `GET /v1/models` lists the chat models that are there, each with the
//!   context it has or would get (`context_length`); `?all=true` also what
//!   answers no chat. `POST /v1/chat/completions`, its `/input_tokens`,
//!   `/v1/completions`, `/v1/embeddings` and `/v1/responses` go to the model
//!   the body names; the last one is translated (`responses`, D-160).
//! - Every request carries the router's token (`Authorization: Bearer`);
//!   it listens on localhost (or a Unix socket) only.
//! - A model's backend starts on its first request: `llama-server` for
//!   GGUF files, candle in-process for embedding models, a configured
//!   server (the Python sidecar) for the repositories it serves. When
//!   loading one would pass the memory budget, the least recently used
//!   others are stopped first, each once its answers are done. Loading goes
//!   on when the request that began it is gone.
//! - The memory that is free is read before each start, and decides the
//!   context. A start that fails for memory is tried with less. A model that
//!   got too little for agent work starts again once there is more.
//! - Responses are passed through as they stream. Where a stream has nothing
//!   to say for a while (a model loads, or reads a long prompt), it gets
//!   comment lines, so that no client gives up.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures_util::StreamExt as _;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full, Limited, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::{Method, Request, Response, StatusCode};
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::{Value, json};
use termos_core::config::models::{Context, LlamaBuild, ModelsConfig, human_bytes};
use termos_hw::accel::Accelerators;
use tokio::sync::{Mutex, mpsc, watch};

use crate::cache::{self, Cache};
use crate::catalog::{self, Kind, LocalModel};
use crate::fit::{self, Estimate, Placement};
use crate::llama;

mod responses;

pub(crate) type Body = BoxBody<Bytes, std::io::Error>;

/// The largest request body (a long conversation).
pub(crate) const MAX_BODY: usize = 32 << 20;

/// How long a server that starts may take to say how it is. The client has
/// no limit of its own, and nothing else starts meanwhile.
const PROBE: Duration = Duration::from_secs(10);

/// How much more memory has to be free before a model starts again for it.
const CLEARLY_MORE: u64 = 512 << 20;

/// Reads the machine's hardware and its free memory.
pub type Detect = Arc<dyn Fn() -> Accelerators + Send + Sync>;

/// How long a stream may be silent.
#[derive(Debug, Clone, Copy)]
pub struct Patience {
    /// Until it is answered with comments. What fails before gets its own
    /// HTTP status.
    pub first: Duration,
    /// Between two comments. Clients give up after a minute or more.
    pub every: Duration,
}

impl Default for Patience {
    fn default() -> Self {
        Self {
            first: Duration::from_secs(5),
            every: Duration::from_secs(15),
        }
    }
}

/// What the router runs with.
pub struct Options {
    pub cache: Cache,
    pub config: ModelsConfig,
    /// Asked once now, before each start, and for the list of models.
    pub detect: Detect,
    /// Where `llama-server` comes from (`Err`: why GGUF models cannot run).
    pub llama: Result<llama::Source, String>,
    pub build: LlamaBuild,
    /// The token clients send.
    pub token: SecretString,
    pub patience: Patience,
}

/// A running backend.
// One per loaded model, always behind an `Arc`: the size difference
// between the variants costs nothing.
#[allow(clippy::large_enum_variant)]
enum Backend {
    /// An OpenAI-compatible server on a local port.
    Http {
        base: String,
        key: SecretString,
        /// The model name it expects in requests.
        name: String,
        child: Mutex<tokio::process::Child>,
    },
    #[cfg(feature = "candle")]
    Embed(Arc<crate::embed::Embedder>),
}

impl Backend {
    /// Whether it still runs. Its process can end by itself, or be ended by
    /// the system for memory.
    async fn runs(&self) -> bool {
        match self {
            Self::Http { child, .. } => matches!(child.lock().await.try_wait(), Ok(None)),
            #[cfg(feature = "candle")]
            Self::Embed(_) => true,
        }
    }

    /// Bytes of files that its process has in memory: the weights of a model
    /// that runs on the CPU. Linux counts them as free, but a model without
    /// them reads them from the disk again for every word.
    async fn files_in_memory(&self) -> u64 {
        match self {
            Self::Http { child, .. } => child.lock().await.id().map_or(0, files_of),
            #[cfg(feature = "candle")]
            Self::Embed(_) => 0,
        }
    }
}

/// A backend that a request (or several, which waited for it together) has.
/// It is not stopped to make room before this is dropped.
struct InUse {
    backend: Arc<Backend>,
    users: watch::Sender<usize>,
    /// The context it has, as it says itself.
    context: Option<u64>,
}

impl InUse {
    fn new(backend: Arc<Backend>, users: watch::Sender<usize>, context: Option<u64>) -> Arc<Self> {
        users.send_modify(|n| *n += 1);
        Arc::new(Self {
            backend,
            users,
            context,
        })
    }
}

impl Drop for InUse {
    fn drop(&mut self) {
        self.users.send_modify(|n| *n -= 1);
    }
}

struct Loaded {
    backend: Arc<Backend>,
    /// The folder it was loaded from.
    dir: PathBuf,
    /// How many have it in use.
    users: watch::Sender<usize>,
    /// The memory it was counted with, and where.
    estimate: Estimate,
    place: Placement,
    used: Instant,
    /// The context it has, as it says itself.
    context: Option<u64>,
    /// What a user should know of it.
    note: Option<String>,
    /// With too little context for agent work, it starts again for more once
    /// this much memory is free without it.
    again_from: Option<u64>,
}

impl Loaded {
    fn new(
        model: &LocalModel,
        backend: Backend,
        (estimate, place): (Estimate, Placement),
        context: Option<u64>,
    ) -> Self {
        Self {
            backend: Arc::new(backend),
            dir: model.dir.clone(),
            users: watch::Sender::new(0),
            estimate,
            place,
            used: Instant::now(),
            context,
            note: None,
            again_from: None,
        }
    }

    /// Whether the next request may start it again, on the machine `freed`
    /// of idle models.
    fn may_start_again(&self, freed: &Accelerators) -> bool {
        !self.busy() && self.again_from.is_some_and(|n| free_memory(freed) >= n)
    }

    fn busy(&self) -> bool {
        *self.users.borrow() > 0
    }

    fn take(&mut self) -> Arc<InUse> {
        self.used = Instant::now();
        InUse::new(Arc::clone(&self.backend), self.users.clone(), self.context)
    }
}

/// Why a model did not start.
#[derive(Debug, Clone)]
struct StartError {
    message: String,
    kind: StartErrorKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartErrorKind {
    /// It did not get its memory.
    Memory,
    /// It would fail the same way again.
    Fatal,
    /// Another try may do (a port taken meanwhile, no network).
    Passing,
}

impl StartError {
    fn new(kind: StartErrorKind, message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind,
        }
    }

    fn passing(message: impl Into<String>) -> Self {
        Self::new(StartErrorKind::Passing, message)
    }
}

impl From<String> for StartError {
    fn from(message: String) -> Self {
        Self::new(StartErrorKind::Fatal, message)
    }
}

type Started = Result<Arc<InUse>, StartError>;

/// The router.
pub struct Router {
    opts: Options,
    loaded: Mutex<BTreeMap<String, Loaded>>,
    /// The models being loaded, and where their outcome will be.
    loading: Mutex<BTreeMap<String, watch::Receiver<Option<Started>>>>,
    /// Starts happen one at a time.
    starting: Mutex<()>,
    /// Becomes true when the router is told to stop.
    stopping: watch::Sender<bool>,
    budget: u64,
}

/// Why a request is not answered by a model.
#[derive(Debug)]
struct Refusal {
    status: StatusCode,
    message: String,
    code: Option<&'static str>,
}

impl Refusal {
    fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
            code: None,
        }
    }

    fn body(&self) -> Value {
        let kind = match self.status.as_u16() {
            401 => "authentication_error",
            404 => "not_found_error",
            400..=499 => "invalid_request_error",
            _ => "server_error",
        };
        json!({"error": {"message": self.message, "type": kind, "code": self.code}})
    }

    fn response(&self) -> Response<Body> {
        json_response(self.status, &self.body())
    }
}

/// A model's answer that has begun, and the model, which stays while it is
/// read.
struct Answer {
    response: reqwest::Response,
    in_use: Arc<InUse>,
}

type Asking = Pin<Box<dyn Future<Output = Result<Answer, Refusal>> + Send>>;

/// The HTTP client for the servers the router started. Unlike the Hub's it
/// waits as long as they work (a CPU reads a long prompt for minutes, and
/// says nothing), and never goes through a proxy.
pub(crate) fn client() -> Result<&'static reqwest::Client, String> {
    static CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            // The first of the two sets TLS up, which reqwest wants for any
            // client.
            crate::hub::client().map_err(|e| e.to_string())?;
            reqwest::Client::builder()
                .no_proxy()
                .pool_max_idle_per_host(0)
                .connect_timeout(Duration::from_secs(5))
                .build()
                .map_err(|e| e.to_string())
        })
        .as_ref()
        .map_err(Clone::clone)
}

pub(crate) fn json_response(status: StatusCode, v: &Value) -> Response<Body> {
    let body = Full::new(Bytes::from(v.to_string()))
        .map_err(|never: Infallible| match never {})
        .boxed();
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(body)
        .unwrap_or_else(|_| {
            Response::new(
                Full::new(Bytes::new())
                    .map_err(|never: Infallible| match never {})
                    .boxed(),
            )
        })
}

fn error(status: StatusCode, message: impl Into<String>) -> Response<Body> {
    Refusal::new(status, message).response()
}

/// Compares in time independent of where the inputs differ.
pub(crate) fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// 128 random bits as hex.
pub fn token() -> Result<SecretString, String> {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).map_err(|e| e.to_string())?;
    Ok(SecretString::from(
        b.iter().map(|x| format!("{x:02x}")).collect::<String>(),
    ))
}

/// A port that is free now, and that nobody here was given before: whoever got
/// it may not listen there yet, and would be taken for the next one's server.
fn free_port() -> std::io::Result<u16> {
    static GIVEN: std::sync::Mutex<BTreeSet<u16>> = std::sync::Mutex::new(BTreeSet::new());
    let find = || std::net::TcpListener::bind(("127.0.0.1", 0))?.local_addr();
    let mut given = GIVEN.lock().unwrap_or_else(|e| e.into_inner());
    for _ in 0..100 {
        let port = find()?.port();
        if given.insert(port) {
            return Ok(port);
        }
    }
    // Nearly all were: the first of them long ago.
    given.clear();
    Ok(find()?.port())
}

impl Router {
    pub fn new(opts: Options) -> Self {
        let hw = (opts.detect)();
        let gpu: u64 = hw.gpus.iter().filter_map(|g| g.total).sum();
        let auto = (hw.memory_total + if hw.unified_memory { 0 } else { gpu }) / 10 * 9;
        let budget = opts.config.memory_budget.map_or(auto, |b| b.0);
        Self {
            opts,
            loaded: Mutex::new(BTreeMap::new()),
            loading: Mutex::new(BTreeMap::new()),
            starting: Mutex::new(()),
            stopping: watch::Sender::new(false),
            budget,
        }
    }

    /// The downloaded models. One that is loaded and was removed since, or
    /// replaced by another version, is stopped. One whose server ended by
    /// itself is no longer loaded.
    async fn models(self: &Arc<Self>) -> Vec<LocalModel> {
        let me = Arc::clone(self);
        let scan = move || catalog::scan(&me.opts.cache, &me.opts.config.servers);
        let Ok(models) = tokio::task::spawn_blocking(scan).await else {
            return Vec::new();
        };
        let there = |id: &str, dir: &Path| models.iter().any(|m| m.id == id && m.dir == dir);
        let mut loaded = self.loaded.lock().await;
        let mut gone = Vec::new();
        for (id, l) in loaded.iter() {
            if !(l.busy() || there(id, &l.dir)) || !l.backend.runs().await {
                gone.push(id.clone());
            }
        }
        let gone: Vec<Loaded> = gone.iter().filter_map(|id| loaded.remove(id)).collect();
        drop(loaded);
        for l in gone {
            tracing::info!("{} was removed, or its server has ended", l.dir.display());
            unload(&l.backend).await;
        }
        models
    }

    /// The machine as it is now, with no more memory than the budget.
    async fn measure(&self) -> Accelerators {
        let detect = Arc::clone(&self.opts.detect);
        let mut hw = tokio::task::spawn_blocking(move || detect())
            .await
            .unwrap_or_default();
        let mapped: u64 = {
            let loaded = self.loaded.lock().await;
            let mut mapped = 0;
            for l in loaded.values() {
                mapped += l.backend.files_in_memory().await;
            }
            mapped
        };
        hw.memory_available = hw.memory_available.saturating_sub(mapped);
        self.within_budget(hw)
    }

    fn within_budget(&self, mut hw: Accelerators) -> Accelerators {
        hw.memory_available = hw.memory_available.min(self.budget);
        for g in &mut hw.gpus {
            g.free = g.free.map(|f| f.min(self.budget));
        }
        hw
    }

    /// Tells every listener to stop (and then every backend).
    pub fn stop(&self) {
        self.stopping.send_replace(true);
    }

    /// Returns once the router is told to stop.
    pub async fn stopped(&self) {
        let mut rx = self.stopping.subscribe();
        let _ = rx.wait_for(|stop| *stop).await;
    }

    /// The ids of the models loaded now.
    pub async fn loaded(&self) -> Vec<String> {
        self.loaded.lock().await.keys().cloned().collect()
    }

    /// Handles one request.
    pub async fn handle(self: &Arc<Self>, req: Request<Incoming>) -> Response<Body> {
        let path = req.uri().path().to_owned();
        let method = req.method().clone();
        if method == Method::GET && path == "/health" {
            return json_response(StatusCode::OK, &json!({"status": "ok"}));
        }
        let auth = req
            .headers()
            .get(hyper::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .unwrap_or("");
        if !same(auth.as_bytes(), self.opts.token.expose_secret().as_bytes()) {
            return error(
                StatusCode::UNAUTHORIZED,
                "a valid router token is required (Authorization: Bearer …)",
            );
        }
        match (method, path.as_str()) {
            (Method::GET, "/v1/models") => {
                let all = req
                    .uri()
                    .query()
                    .is_some_and(|q| q.split('&').any(|p| p == "all=true"));
                json_response(StatusCode::OK, &self.list(all).await)
            }
            (Method::POST, "/admin/stop") => {
                self.stop();
                json_response(StatusCode::OK, &json!({"stopping": true}))
            }
            (
                Method::POST,
                "/v1/chat/completions"
                | "/v1/chat/completions/input_tokens"
                | "/v1/completions"
                | "/v1/embeddings"
                | responses::PATH,
            ) => {
                let body = match Limited::new(req.into_body(), MAX_BODY).collect().await {
                    Ok(b) => b.to_bytes(),
                    Err(_) => {
                        return error(StatusCode::PAYLOAD_TOO_LARGE, "the request is too large");
                    }
                };
                if path == responses::PATH {
                    self.respond(&body).await
                } else {
                    self.forward(&path, &body).await
                }
            }
            _ => error(StatusCode::NOT_FOUND, format!("no such endpoint: {path}")),
        }
    }

    /// The models as `GET /v1/models` gives them; `all`: also those that
    /// answer no chat.
    async fn list(self: &Arc<Self>, all: bool) -> Value {
        struct Now {
            context: Option<u64>,
            note: Option<String>,
            estimate: Estimate,
            /// The next request would start it again.
            again: bool,
        }
        let models = self.models().await;
        let hw = self.measure().await;
        let freed = self.without_idle(&hw).await;
        let loaded: BTreeMap<String, Now> = self
            .loaded
            .lock()
            .await
            .iter()
            .map(|(id, l)| {
                let now = Now {
                    context: l.context,
                    note: l.note.clone(),
                    estimate: l.estimate,
                    again: l.may_start_again(&freed),
                };
                (id.clone(), now)
            })
            .collect();
        let loading: Vec<String> = self.loading.lock().await.keys().cloned().collect();
        let me = Arc::clone(self);
        // It reads the files' headers the first time.
        let data = tokio::task::spawn_blocking(move || {
            let mut data = Vec::new();
            for m in models {
                let chat = m.is_chat();
                if !chat && !all {
                    continue;
                }
                let now = loaded.get(&m.id);
                let next = (chat && matches!(m.kind, Kind::Gguf { .. }))
                    .then(|| me.expect(&m, &hw, &freed))
                    .filter(|(est, _)| match now {
                        Some(now) => now.again && fit::too_short(est.context).is_none(),
                        None => true,
                    });
                let (context, note, estimate) = match (next, now) {
                    (Some((est, place)), _) => {
                        (Some(est.context), me.note(&m, &est, place, None), Some(est))
                    }
                    (None, Some(now)) => (now.context, now.note.clone(), Some(now.estimate)),
                    (None, None) => (None, None, None),
                };
                let kind = match &m.kind {
                    Kind::Gguf { .. } => "llama.cpp",
                    Kind::Embedding => "candle",
                    Kind::Server { .. } => "server",
                };
                let mut v = json!({
                    "id": m.id, "object": "model", "created": 0, "owned_by": "termos",
                    "termos": {
                        "repo": m.repo,
                        "kind": kind,
                        "size": m.size,
                        "chat": chat,
                        "tools": m.header().is_none_or(|h| h.has_tools()),
                        "loaded": now.is_some(),
                        "loading": loading.contains(&m.id),
                    }
                });
                if let Some(context) = context {
                    v["context_length"] = json!(context);
                }
                if let Some(note) = m.incomplete().or(note) {
                    v["termos"]["note"] = json!(note);
                }
                if let Some(e) = estimate {
                    v["termos"]["estimate"] = json!({
                        "weights": e.weights, "on_disk": e.on_disk, "kv_cache": e.kv_cache,
                        "overhead": e.overhead, "host_cache": e.host_cache, "known": e.known,
                    });
                }
                data.push(v);
            }
            data
        })
        .await
        .unwrap_or_default();
        json!({"object": "list", "data": data})
    }

    /// The context for a model on `hw`, and where it runs then.
    fn choose(&self, model: &LocalModel, hw: &Accelerators) -> (Estimate, Placement) {
        fit::choose(
            model.size,
            model.shape().as_ref(),
            self.opts.config.context,
            hw,
            llama::uses_gpu(self.opts.build),
        )
    }

    /// The context a model gets from its next request, and where it runs
    /// then. `freed`: the machine without its idle models, which make way
    /// when it would else be too short for agent work.
    fn expect(
        &self,
        model: &LocalModel,
        hw: &Accelerators,
        freed: &Accelerators,
    ) -> (Estimate, Placement) {
        let now = self.choose(model, hw);
        if fit::too_short(now.0.context).is_none() {
            return now;
        }
        let then = self.choose(model, freed);
        if then.0.context > now.0.context {
            then
        } else {
            now
        }
    }

    /// The machine once the models that nobody uses now are gone.
    async fn without_idle(&self, hw: &Accelerators) -> Accelerators {
        let loaded = self.loaded.lock().await;
        let idle = loaded.values().filter(|l| !l.busy());
        let idle: Vec<_> = idle.map(|l| (l.estimate, l.place)).collect();
        self.within_budget(fit::without(hw, &idle))
    }

    /// What a user should know of a model with the context it has or would
    /// get, and what to do about it; `wanted`: what it did not get the memory
    /// for.
    fn note(
        &self,
        model: &LocalModel,
        est: &Estimate,
        place: Placement,
        wanted: Option<u64>,
    ) -> Option<String> {
        let mut parts = Vec::new();
        let has = format!("{} of context", fit::tokens(est.context));
        if let Some(wanted) = wanted {
            let wanted = fit::tokens(wanted);
            parts.push(format!("{wanted} of context did not fit in memory"));
        } else if place == Placement::TooBig {
            parts.push(format!("{has} may not fit in memory"));
        }
        if let Some(short) = fit::too_short(est.context) {
            let own = model.shape().and_then(|s| s.context);
            let why = match self.opts.config.context {
                _ if own == Some(est.context) => "all this model can: take another one".to_owned(),
                Context::Tokens(_) => {
                    "your number of [models] context. \"auto\" takes what fits, after \
                     `termos models stop`"
                        .to_owned()
                }
                Context::Auto => format!(
                    "what the free memory allows. Close something or take a smaller file \
                     (`termos model info {}`)",
                    model.repo
                ),
            };
            parts.push(format!("{has} is {short}, and {why}"));
        }
        if model.header().is_some_and(|h| !h.has_tools()) {
            parts.push(catalog::NO_TOOLS.to_owned());
        }
        (!parts.is_empty()).then(|| parts.join("; "))
    }

    /// The request in `body`, and the model it names.
    async fn read(self: &Arc<Self>, body: &[u8]) -> Result<(LocalModel, Value), Refusal> {
        let v: Value = serde_json::from_slice(body).map_err(|e| {
            Refusal::new(
                StatusCode::BAD_REQUEST,
                format!("the body is not JSON: {e}"),
            )
        })?;
        let Some(id) = v.get("model").and_then(Value::as_str) else {
            return Err(Refusal::new(
                StatusCode::BAD_REQUEST,
                "the body names no `model`",
            ));
        };
        let models = self.models().await;
        let Some(model) = catalog::find(&models, id).cloned() else {
            return Err(Refusal::new(
                StatusCode::NOT_FOUND,
                format!("no local model `{id}`: `termos model pull {id}` fetches it"),
            ));
        };
        if let Some(why) = model.incomplete() {
            return Err(Refusal::new(
                StatusCode::NOT_FOUND,
                format!("{id} is {why}"),
            ));
        }
        Ok((model, v))
    }

    async fn forward(self: &Arc<Self>, path: &str, body: &[u8]) -> Response<Body> {
        let (model, v) = match self.read(body).await {
            Ok(read) => read,
            Err(refusal) => return refusal.response(),
        };
        #[cfg(feature = "candle")]
        if model.kind == Kind::Embedding {
            return self.embed(&model, path, &v).await;
        }
        let streams = v.get("stream") == Some(&Value::Bool(true))
            && matches!(path, "/v1/chat/completions" | "/v1/completions");
        let mut asking: Asking = Box::pin(Arc::clone(self).ask(model, path.to_owned(), v));
        let asked = if streams {
            match tokio::time::timeout(self.opts.patience.first, &mut asking).await {
                Ok(asked) => asked,
                Err(_) => return self.answer_later(asking),
            }
        } else {
            asking.await
        };
        match asked {
            Ok(answer) => pass_on(answer),
            Err(refusal) => refusal.response(),
        }
    }

    /// Sends a request to its model, which is started if needed, until the
    /// answer begins.
    async fn ask(
        self: Arc<Self>,
        model: LocalModel,
        path: String,
        mut v: Value,
    ) -> Result<Answer, Refusal> {
        let in_use = self.ensure(&model).await.map_err(|e| refused(&model, &e))?;
        // Only an embedding model runs in here, and it was answered already.
        #[cfg_attr(not(feature = "candle"), allow(irrefutable_let_patterns))]
        let Backend::Http {
            base, key, name, ..
        } = &*in_use.backend
        else {
            return Err(Refusal::new(
                StatusCode::BAD_REQUEST,
                format!("{} answers no chat", model.id),
            ));
        };
        v["model"] = json!(name);
        let sent = client()
            .map_err(|e| Refusal::new(StatusCode::INTERNAL_SERVER_ERROR, e))?
            .post(format!("{base}{path}"))
            .bearer_auth(key.expose_secret())
            .header("content-type", "application/json")
            .body(v.to_string())
            .send()
            .await;
        match sent {
            Ok(response) => Ok(Answer { response, in_use }),
            Err(e) => Err(Refusal::new(
                StatusCode::BAD_GATEWAY,
                format!("the backend did not answer: {e}"),
            )),
        }
    }

    /// Answers a stream at once, with comments until its model has begun.
    /// llama-server sends nothing, not even headers, before it has loaded
    /// and read the whole prompt. What goes wrong from now on is an event of
    /// the stream.
    fn answer_later(&self, mut asking: Asking) -> Response<Body> {
        let (tx, rx) = mpsc::channel::<Result<Frame<Bytes>, std::io::Error>>(8);
        let every = self.opts.patience.every;
        tokio::spawn(async move {
            let say = async |text: String| tx.send(Ok(Frame::data(Bytes::from(text)))).await;
            let mut tick = tokio::time::interval(every);
            let asked = loop {
                tokio::select! {
                    asked = &mut asking => break asked,
                    _ = tick.tick() => {
                        if say(": waiting for the model\n\n".to_owned()).await.is_err() {
                            return;
                        }
                    }
                    // The client is gone. Loading goes on without it.
                    () = tx.closed() => return,
                }
            };
            let answer = match asked {
                Ok(a) if a.response.status().is_success() => a,
                Ok(a) => {
                    let _ = say(event(&error_of(a.response).await)).await;
                    return;
                }
                Err(refusal) => {
                    let _ = say(event(&refusal.body())).await;
                    return;
                }
            };
            let _in_use = answer.in_use;
            let mut body = answer.response.bytes_stream();
            loop {
                let chunk = tokio::select! {
                    chunk = body.next() => chunk,
                    () = tx.closed() => return,
                };
                let Some(chunk) = chunk else { return };
                let frame = chunk.map(Frame::data).map_err(std::io::Error::other);
                let broken = frame.is_err();
                if tx.send(frame).await.is_err() || broken {
                    return;
                }
            }
        });
        event_stream(rx)
    }

    #[cfg(feature = "candle")]
    async fn embed(self: &Arc<Self>, model: &LocalModel, path: &str, v: &Value) -> Response<Body> {
        if path != "/v1/embeddings" {
            return error(
                StatusCode::BAD_REQUEST,
                format!("{} is an embedding model: use /v1/embeddings", model.id),
            );
        }
        let texts: Vec<String> = match v.get("input") {
            Some(Value::String(s)) => vec![s.clone()],
            Some(Value::Array(a)) if a.iter().all(Value::is_string) => a
                .iter()
                .filter_map(|x| x.as_str().map(str::to_owned))
                .collect(),
            _ => {
                return error(
                    StatusCode::BAD_REQUEST,
                    "`input` must be a string or a list of strings",
                );
            }
        };
        let in_use = match self.ensure(model).await {
            Ok(b) => b,
            Err(e) => return refused(model, &e).response(),
        };
        let Backend::Embed(e) = &*in_use.backend else {
            return error(StatusCode::INTERNAL_SERVER_ERROR, "not an embedding model");
        };
        let e = Arc::clone(e);
        match tokio::task::spawn_blocking(move || e.embed(&texts)).await {
            Ok(Ok((vectors, tokens))) => {
                let data: Vec<Value> = vectors
                    .into_iter()
                    .enumerate()
                    .map(|(i, emb)| json!({"object": "embedding", "index": i, "embedding": emb}))
                    .collect();
                json_response(
                    StatusCode::OK,
                    &json!({
                        "object": "list", "data": data, "model": model.id,
                        "usage": {"prompt_tokens": tokens, "total_tokens": tokens}
                    }),
                )
            }
            Ok(Err(e)) => error(StatusCode::INTERNAL_SERVER_ERROR, e),
            Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        }
    }

    /// The model's backend, started if needed. Starting belongs to the
    /// router: it goes on when nobody waits any more, and whoever asks for
    /// the model meanwhile waits for the same start.
    async fn ensure(self: &Arc<Self>, model: &LocalModel) -> Started {
        let again = self.gets_more_now(model).await;
        let mut outcome = {
            let mut loading = self.loading.lock().await;
            let mut loaded = self.loaded.lock().await;
            let there = loaded.get_mut(&model.id);
            if let Some(l) = there.filter(|l| !again || l.busy()) {
                return Ok(l.take());
            }
            let old = loaded.remove(&model.id);
            drop(loaded);
            if let Some(rx) = loading.get(&model.id) {
                rx.clone()
            } else {
                let (tx, rx) = watch::channel(None);
                loading.insert(model.id.clone(), rx.clone());
                let (me, model) = (Arc::clone(self), model.clone());
                tokio::spawn(async move {
                    let start = async {
                        if let Some(old) = old {
                            unload(&old.backend).await;
                        }
                        me.load(&model).await
                    };
                    let started = tokio::select! {
                        started = start => started,
                        () = me.stopped() => Err(StartError::passing("the router is stopping")),
                    };
                    if let Err(e) = &started {
                        tracing::warn!("{} did not start: {}", model.id, e.message);
                    }
                    me.loading.lock().await.remove(&model.id);
                    tx.send_replace(Some(started));
                });
                rx
            }
        };
        match outcome.wait_for(Option::is_some).await {
            Ok(started) => started
                .clone()
                .unwrap_or_else(|| Err(StartError::passing("loading ended"))),
            Err(_) => Err(StartError::passing("loading ended")),
        }
    }

    /// Whether a model that is loaded with too little context for agent work
    /// would get enough of it if it were started now.
    async fn gets_more_now(&self, model: &LocalModel) -> bool {
        // Most have enough: nothing is measured for them.
        let short = |l: &Loaded| l.again_from.is_some();
        if !self.loaded.lock().await.get(&model.id).is_some_and(short) {
            return false;
        }
        let hw = self.measure().await;
        let freed = self.without_idle(&hw).await;
        let may = |l: &Loaded| l.may_start_again(&freed);
        if !self.loaded.lock().await.get(&model.id).is_some_and(may) {
            return false;
        }
        let (est, _) = self.expect(model, &hw, &freed);
        let more = fit::too_short(est.context).is_none();
        if more {
            tracing::info!(
                "{} starts again, now that there is memory for more",
                model.id
            );
        }
        more
    }

    async fn load(self: &Arc<Self>, model: &LocalModel) -> Started {
        let _one = self.starting.lock().await;
        let mut loaded = match &model.kind {
            Kind::Gguf { .. } => self.load_gguf(model).await?,
            kind => {
                // Other servers manage their own memory: counted with a
                // conversation as long as llama.cpp would get here.
                let counted = match kind {
                    Kind::Server { .. } => self.choose(model, &self.measure().await),
                    _ => (Estimate::weights_only(model.size), Placement::Cpu),
                };
                let bytes = counted.0.total();
                self.make_room(bytes).await;
                tracing::info!("starting {} ({bytes} bytes estimated)", model.id);
                let (backend, context) = match kind {
                    Kind::Server { name } => self.start_server(model, name).await?,
                    _ => (self.start_embedder(model).await?, None),
                };
                Loaded::new(model, backend, counted, context)
            }
        };
        cache::touch(&model.dir);
        let in_use = loaded.take();
        self.loaded.lock().await.insert(model.id.clone(), loaded);
        Ok(in_use)
    }

    /// Starts llama-server with the context that fits the memory that is
    /// free now, and with less when it does not get even that.
    async fn load_gguf(self: &Arc<Self>, model: &LocalModel) -> Result<Loaded, StartError> {
        let source = self.opts.llama.clone()?;
        let auto = self.opts.config.context == Context::Auto;
        // Parsed off the event loop: a header is several MiB.
        let of = model.clone();
        let shape = tokio::task::spawn_blocking(move || of.shape())
            .await
            .map_err(|e| StartError::passing(e.to_string()))?;
        let (mut est, mut place, free) = loop {
            let hw = self.measure().await;
            let (est, place) = self.choose(model, &hw);
            // One that is larger than all the memory there is would start,
            // and read itself from the disk for every word, with the whole
            // machine waiting.
            let gpus = hw.gpus.iter().filter_map(|g| g.total);
            let all = gpus.fold(hw.memory_total, u64::saturating_add);
            if auto && hw.memory_total > 0 && est.weights > all {
                let why = self.no_memory(&est, shape.as_ref(), &hw, auto);
                return Err(StartError::new(StartErrorKind::Memory, why));
            }
            if self.make_room(est.total()).await {
                continue;
            }
            if auto && self.trade_an_idle_one(model, &hw, &est).await {
                continue;
            }
            break (est, place, free_memory(&self.without_idle(&hw).await));
        };
        let first = est.context;
        let binary = tokio::task::spawn_blocking({
            let source = source.clone();
            move || source.binary()
        })
        .await
        .map_err(|e| StartError::passing(e.to_string()))?
        .map_err(StartError::passing)?;
        loop {
            tracing::info!(
                "starting {} with {} tokens of context ({} bytes estimated: {}{})",
                model.id,
                est.context,
                est.total(),
                place.describe(),
                if est.known { "" } else { ", a cautious count" }
            );
            let failed = match self.start_llama(model, &source, &binary, &est).await {
                Ok((backend, context)) => {
                    let wanted = (est.context < first).then_some(first);
                    let est = Estimate {
                        context: context.unwrap_or(est.context),
                        ..est
                    };
                    let own = shape.as_ref().and_then(|s| s.context);
                    let mut loaded = Loaded::new(model, backend, (est, place), Some(est.context));
                    loaded.note = self.note(model, &est, place, wanted);
                    let short = fit::too_short(est.context).is_some() && own != Some(est.context);
                    // With as much as now it would only get the same again,
                    // whatever the estimate says.
                    loaded.again_from = (auto && short).then(|| free.saturating_add(CLEARLY_MORE));
                    return Ok(loaded);
                }
                Err(e) => e,
            };
            if failed.kind != StartErrorKind::Memory {
                return Err(failed);
            }
            let hw = self.measure().await;
            let less = fit::smaller(est.context).filter(|_| auto);
            let Some(less) = less else {
                return Err(StartError::new(
                    StartErrorKind::Memory,
                    self.no_memory(&est, shape.as_ref(), &hw, auto),
                ));
            };
            tracing::warn!(
                "{} did not get its memory with {} tokens of context, trying {less}: {}",
                model.id,
                est.context,
                failed.message
            );
            est = Estimate::new(model.size, shape.as_ref(), less);
            place = fit::place(&est, &hw, llama::uses_gpu(self.opts.build));
        }
    }

    /// What to do about a model that does not get its memory.
    fn no_memory(
        &self,
        est: &Estimate,
        shape: Option<&fit::Shape>,
        hw: &Accelerators,
        auto: bool,
    ) -> String {
        let gpu = llama::uses_gpu(self.opts.build);
        let mut free = format!("{} of memory", human_bytes(hw.memory_available));
        if gpu && let Some(vram) = hw.best_gpu_free() {
            free.push_str(&format!(" and {} on the GPU", human_bytes(vram)));
        }
        let mut s = format!(
            "not enough memory, even for {} tokens of context: it needs about {}, and {free} are free.",
            est.context,
            human_bytes(est.total()),
        );
        if !auto {
            s = format!(
                "not enough memory for the {} tokens of [models] context: that needs about {}, and {free} are \
                 free. \"auto\" takes what fits, after `termos models stop`.",
                est.context,
                human_bytes(est.total()),
            );
            let (fits, place) = fit::choose(est.files(), shape, Context::Auto, hw, gpu);
            if place != Placement::TooBig {
                s.push_str(&format!(" Now that would be {}.", fits.context));
            }
            return s;
        }
        let plain = fit::Shape::default();
        let most = fit::largest(
            shape.unwrap_or(&plain),
            Context::Tokens(u32::try_from(fit::LEAST).unwrap_or(u32::MAX)),
            hw,
            gpu,
            |_, p| p != Placement::TooBig,
        );
        if most > 0 {
            s.push_str(&format!(
                " A file of up to about {} would fit: a smaller quantization, or a smaller model.",
                human_bytes(most)
            ));
        }
        s
    }

    /// Stops an idle model when the new one would else be too short for
    /// agent work and gets more without it. Returns whether one was stopped.
    async fn trade_an_idle_one(
        &self,
        model: &LocalModel,
        hw: &Accelerators,
        est: &Estimate,
    ) -> bool {
        let freed = self.without_idle(hw).await;
        if self.expect(model, hw, &freed).0.context <= est.context {
            return false;
        }
        let Some((id, idle)) = self.take_idle().await else {
            return false;
        };
        tracing::info!("unloading {id}, which is idle, for more context");
        unload(&idle.backend).await;
        true
    }

    /// Takes the model that nobody has used for longest out of the loaded
    /// ones.
    async fn take_idle(&self) -> Option<(String, Loaded)> {
        let mut loaded = self.loaded.lock().await;
        let idle = loaded.iter().filter(|(_, l)| !l.busy());
        let id = idle.min_by_key(|(_, l)| l.used)?.0.clone();
        loaded.remove_entry(&id)
    }

    /// Stops the least recently used models until `bytes` more fit the
    /// budget. One that is answering is waited for: its client would only ask
    /// again, and stop the new one in turn. Returns whether any was stopped.
    async fn make_room(&self, bytes: u64) -> bool {
        let mut any = false;
        loop {
            let in_use: Vec<_> = {
                let loaded = self.loaded.lock().await;
                let used = loaded
                    .values()
                    .fold(0u64, |sum, l| sum.saturating_add(l.estimate.total()));
                if used.saturating_add(bytes) <= self.budget || loaded.is_empty() {
                    return any;
                }
                loaded.values().map(|l| l.users.subscribe()).collect()
            };
            if let Some((id, idle)) = self.take_idle().await {
                tracing::info!("unloading {id} to make room");
                // Its memory is free once it has exited.
                unload(&idle.backend).await;
                any = true;
                continue;
            }
            tracing::info!("waiting for a model to finish its answer, to make room");
            let done = in_use.into_iter().map(|mut users| {
                Box::pin(async move {
                    let _ = users.wait_for(|n| *n == 0).await;
                })
            });
            futures_util::future::select_all(done).await;
        }
    }

    /// Starts llama-server, and asks it for the context it has.
    async fn start_llama(
        &self,
        model: &LocalModel,
        source: &llama::Source,
        binary: &Path,
        est: &Estimate,
    ) -> Result<(Backend, Option<u64>), StartError> {
        let header = model.header();
        let shape = header.as_ref().and_then(|h| h.shape());
        let port = free_port().map_err(|e| StartError::passing(e.to_string()))?;
        let key = token()?;
        let launch = llama::Launch {
            model: model
                .gguf_path()
                .ok_or_else(|| "not a GGUF model".to_owned())?,
            alias: model.id.clone(),
            port,
            context: est.context,
            host: fit::HostCache::new(shape.as_ref(), est.context),
            cpu_only: !llama::uses_gpu(self.opts.build),
            table_on_disk: est.on_disk > 0,
            jinja: header.as_ref().is_some_and(|h| h.has_chat_template()),
            embeddings: header.as_ref().is_some_and(|h| h.has("pooling_type")),
        };
        let mut cmd = tokio::process::Command::new(binary);
        cmd.args(launch.args());
        // The key goes in the environment, not on the command line, where
        // every local user could read it.
        cmd.env(llama::KEY_VAR, key.expose_secret());
        if let Some(dir) = binary.parent() {
            // Its shared libraries sit beside it.
            cmd.current_dir(dir);
            let var = if cfg!(target_os = "macos") {
                "DYLD_LIBRARY_PATH"
            } else {
                "LD_LIBRARY_PATH"
            };
            if cfg!(unix) {
                let mut paths = llama::library_dirs(binary, source);
                paths.extend(std::env::var_os(var).iter().flat_map(std::env::split_paths));
                if let Ok(joined) = std::env::join_paths(paths) {
                    cmd.env(var, joined);
                }
            }
        }
        let base = format!("http://127.0.0.1:{port}");
        let mut child = spawn_and_wait(
            cmd,
            &base,
            "/health",
            &key,
            Duration::from_secs(600),
            &model.id,
        )
        .await?;
        // A llama-server that ignored the key would serve anyone on this
        // machine: check that it refuses a request without it.
        let unauthorized = client()?
            .post(format!("{base}/v1/chat/completions"))
            .header("content-type", "application/json")
            .body("{}")
            .timeout(PROBE)
            .send()
            .await
            .map(|r| r.status().as_u16())
            .map_err(|e| e.to_string());
        if unauthorized != Ok(401) {
            let _ = child.start_kill();
            return Err(format!(
                "llama-server did not take its API key from {} (a request without it got {unauthorized:?}); \
                 use a newer llama.cpp",
                llama::KEY_VAR
            )
            .into());
        }
        let context = context_of(&base, &key).await;
        let backend = Backend::Http {
            base,
            key,
            name: model.id.clone(),
            child: Mutex::new(child),
        };
        Ok((backend, context))
    }

    async fn start_server(
        &self,
        model: &LocalModel,
        name: &str,
    ) -> Result<(Backend, Option<u64>), StartError> {
        let cfg = self
            .opts
            .config
            .servers
            .get(name)
            .ok_or_else(|| format!("no [models.servers.{name}]"))?;
        if cfg.command.is_empty() {
            return Err(format!("[models.servers.{name}] has no command").into());
        }
        let port = free_port().map_err(|e| StartError::passing(e.to_string()))?;
        let key = token()?;
        let fill = |a: &str| {
            a.replace("{model}", &model.dir.display().to_string())
                .replace("{repo}", &model.repo)
                .replace("{port}", &port.to_string())
                .replace("{cache}", &self.opts.cache.dir.display().to_string())
                .replace("{token}", key.expose_secret())
        };
        let argv: Vec<String> = cfg.command.iter().map(|a| fill(a)).collect();
        let mut cmd = tokio::process::Command::new(&argv[0]);
        cmd.args(&argv[1..]);
        // Hugging Face libraries find the models where TermOS put them,
        // and do not download behind its back.
        cmd.env("HF_HUB_CACHE", &self.opts.cache.dir)
            .env("HF_HUB_OFFLINE", "1");
        for (k, v) in &cfg.env {
            cmd.env(k, fill(v));
        }
        let base = format!("http://127.0.0.1:{port}");
        let wait = Duration::from_secs(cfg.start_timeout.unwrap_or(900));
        let child = spawn_and_wait(cmd, &base, "/v1/models", &key, wait, &model.id).await?;
        let context = context_of(&base, &key).await;
        let backend = Backend::Http {
            base,
            key,
            name: model.repo.clone(),
            child: Mutex::new(child),
        };
        Ok((backend, context))
    }

    async fn start_embedder(&self, model: &LocalModel) -> Result<Backend, StartError> {
        #[cfg(feature = "candle")]
        {
            let dir = model.dir.clone();
            let e = tokio::task::spawn_blocking(move || crate::embed::Embedder::load(&dir))
                .await
                .map_err(|e| e.to_string())??;
            Ok(Backend::Embed(Arc::new(e)))
        }
        #[cfg(not(feature = "candle"))]
        {
            let _ = model;
            Err("this build of TermOS has no candle backend"
                .to_owned()
                .into())
        }
    }

    /// Stops every backend, and waits for them to exit.
    pub async fn stop_all(&self) {
        // One that is loading now is told, and ends its own process.
        self.stop();
        let _one = self.starting.lock().await;
        let all = std::mem::take(&mut *self.loaded.lock().await);
        for l in all.into_values() {
            unload(&l.backend).await;
        }
    }
}

/// Stops a backend's process and waits (a few seconds at most) for it to
/// exit. A request still streaming from it ends there.
async fn unload(backend: &Backend) {
    match backend {
        Backend::Http { child, .. } => {
            let mut c = child.lock().await;
            let _ = c.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(5), c.wait()).await;
        }
        // Dropped with the last reference.
        #[cfg(feature = "candle")]
        Backend::Embed(_) => {}
    }
}

/// Starts `cmd` and waits until `base + probe` answers 200, the process
/// exits (the error carries its last output), or `timeout` passes.
async fn spawn_and_wait(
    mut cmd: tokio::process::Command,
    base: &str,
    probe: &str,
    key: &SecretString,
    timeout: Duration,
    what: &str,
) -> Result<tokio::process::Child, StartError> {
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("cannot start the backend: {e}"))?;
    let tail: Arc<std::sync::Mutex<VecDeque<String>>> = Arc::default();
    // It says so well before its last words.
    let no_memory = Arc::new(AtomicBool::new(false));
    let mut reader = None;
    if let Some(err) = child.stderr.take() {
        let tail = Arc::clone(&tail);
        let no_memory = Arc::clone(&no_memory);
        let what = what.to_owned();
        reader = Some(tokio::spawn(async move {
            use tokio::io::AsyncBufReadExt as _;
            let mut lines = tokio::io::BufReader::new(err).lines();
            while let Ok(Some(l)) = lines.next_line().await {
                tracing::debug!(model = %what, "{l}");
                if llama::out_of_memory(&l) {
                    no_memory.store(true, Ordering::Relaxed);
                }
                if let Ok(mut t) = tail.lock() {
                    if t.len() >= 20 {
                        t.pop_front();
                    }
                    t.push_back(l);
                }
            }
        }));
    }
    let client = client()?;
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            // What it wrote last may still be on its way.
            if let Some(reader) = reader.take() {
                let _ = tokio::time::timeout(Duration::from_secs(2), reader).await;
            }
            let last = tail
                .lock()
                .map(|t| t.iter().cloned().collect::<Vec<_>>().join("\n"))
                .unwrap_or_default();
            let kind = if no_memory.load(Ordering::Relaxed) || killed(status) {
                StartErrorKind::Memory
            } else if last.contains("couldn't bind") {
                StartErrorKind::Passing
            } else {
                StartErrorKind::Fatal
            };
            return Err(StartError::new(
                kind,
                format!("the backend exited ({status}) while starting:\n{last}"),
            ));
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if let Ok(r) = client
            .get(format!("{base}{probe}"))
            .bearer_auth(key.expose_secret())
            .timeout(PROBE.min(left.max(Duration::from_secs(1))))
            .send()
            .await
            && r.status().is_success()
        {
            return Ok(child);
        }
        if Instant::now() > deadline {
            return Err(format!("the backend did not start within {}s", timeout.as_secs()).into());
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// All the free memory of a machine, for a comparison with itself.
fn free_memory(hw: &Accelerators) -> u64 {
    let gpus = hw.gpus.iter().filter_map(|g| g.free);
    gpus.fold(hw.memory_available, u64::saturating_add)
}

/// Bytes of files that a process has in memory. Only Linux counts them as
/// free, so elsewhere there are none.
fn files_of(pid: u32) -> u64 {
    if !cfg!(target_os = "linux") {
        return 0;
    }
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
    status
        .lines()
        .find_map(|l| l.strip_prefix("RssFile:"))
        .and_then(|l| l.trim().strip_suffix("kB")?.trim().parse::<u64>().ok())
        .map_or(0, |kib| kib.saturating_mul(1024))
}

/// Whether the system ended a process, which it does when memory runs out.
/// A CPU build gets all it asks for and is killed when it uses it.
fn killed(status: std::process::ExitStatus) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt as _;
        status.signal() == Some(9)
    }
    #[cfg(not(unix))]
    {
        let _ = status;
        false
    }
}

/// The context a server says it has: llama-server's `meta.n_ctx`, vLLM's
/// `max_model_len`.
async fn context_of(base: &str, key: &SecretString) -> Option<u64> {
    let answer = client()
        .ok()?
        .get(format!("{base}/v1/models"))
        .bearer_auth(key.expose_secret())
        .timeout(PROBE)
        .send()
        .await
        .ok()?;
    let body = Limited::new(reqwest::Body::from(answer), 1 << 20)
        .collect()
        .await
        .ok()?
        .to_bytes();
    let v: Value = serde_json::from_slice(&body).ok()?;
    let model = v.pointer("/data/0")?;
    ["/meta/n_ctx", "/max_model_len", "/context_length"]
        .iter()
        .find_map(|p| model.pointer(p).and_then(Value::as_u64))
}

/// The answer to a request whose model did not start. One that would fail
/// again is the request's fault (4xx): clients try a 503 again, and each
/// try would load the model once more.
fn refused(model: &LocalModel, e: &StartError) -> Refusal {
    let (status, code) = match e.kind {
        StartErrorKind::Memory => (StatusCode::UNPROCESSABLE_ENTITY, "insufficient_memory"),
        StartErrorKind::Fatal => (StatusCode::UNPROCESSABLE_ENTITY, "model_not_started"),
        StartErrorKind::Passing => (StatusCode::SERVICE_UNAVAILABLE, "model_not_started"),
    };
    Refusal {
        status,
        message: format!("{}: {}", model.id, e.message),
        code: Some(code),
    }
}

/// The answer to a request for a stream, as it is sent to `rx`.
fn event_stream(rx: mpsc::Receiver<Result<Frame<Bytes>, std::io::Error>>) -> Response<Body> {
    let stream = futures_util::stream::unfold(rx, |mut rx| async {
        rx.recv().await.map(|frame| (frame, rx))
    });
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream")
        .header("cache-control", "no-cache")
        .body(BodyExt::boxed(StreamBody::new(stream)))
        .unwrap_or_else(|_| {
            error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "cannot build the response",
            )
        })
}

/// Hands a model's answer on as it comes.
fn pass_on(answer: Answer) -> Response<Body> {
    // The model is in use as long as this is read.
    pass(answer.response, answer.in_use)
}

/// Hands a server's answer on as it comes, and keeps `with` until it is read.
pub(crate) fn pass(
    response: reqwest::Response,
    with: impl Send + Sync + 'static,
) -> Response<Body> {
    let status =
        StatusCode::from_u16(response.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/json")
        .to_owned();
    let stream = response.bytes_stream().map(move |r| {
        let _with = &with;
        r.map(Frame::data).map_err(std::io::Error::other)
    });
    Response::builder()
        .status(status)
        .header("content-type", content_type)
        .body(BodyExt::boxed(StreamBody::new(stream)))
        .unwrap_or_else(|_| {
            error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "cannot build the response",
            )
        })
}

/// An answer that is an error, as the event of a stream: with the fields the
/// server gave it (llama-server's `n_prompt_tokens` and `n_ctx`).
async fn error_of(response: reqwest::Response) -> Value {
    let status = response.status().as_u16();
    let body = Limited::new(reqwest::Body::from(response), 64 << 10)
        .collect()
        .await
        .map(http_body_util::Collected::to_bytes)
        .unwrap_or_default();
    serde_json::from_slice::<Value>(&body)
        .ok()
        .filter(|v| v.get("error").is_some())
        .unwrap_or_else(|| {
            json!({"error": {
                "message": format!("HTTP {status}: {}", String::from_utf8_lossy(&body)),
                "type": "server_error", "code": status,
            }})
        })
}

/// One event of a stream. JSON has no line breaks of its own.
fn event(v: &Value) -> String {
    format!("data: {v}\n\n")
}

/// Serves `router` on `listener` until it is told to stop.
pub async fn serve_tcp(router: Arc<Router>, listener: tokio::net::TcpListener) {
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let Ok((stream, _)) = accepted else { continue };
                spawn_connection(Arc::clone(&router), stream);
            }
            () = router.stopped() => break,
        }
    }
    router.stop_all().await;
}

/// Serves `router` on a Unix socket until it is told to stop.
#[cfg(unix)]
pub async fn serve_unix(router: Arc<Router>, listener: tokio::net::UnixListener) {
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let Ok((stream, _)) = accepted else { continue };
                spawn_connection(Arc::clone(&router), stream);
            }
            () = router.stopped() => break,
        }
    }
    router.stop_all().await;
}

fn spawn_connection<S>(router: Arc<Router>, stream: S)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let svc = hyper::service::service_fn(move |req| {
            let r = Arc::clone(&router);
            async move { Ok::<_, Infallible>(r.handle(req).await) }
        });
        let _ = hyper::server::conn::http1::Builder::new()
            .serve_connection(hyper_util::rt::TokioIo::new(stream), svc)
            .await;
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The system gives one again as soon as nobody listens there.
    #[test]
    fn no_port_is_given_out_twice() {
        let mut all = BTreeSet::new();
        for n in 0..2000 {
            let port = free_port().expect("a port");
            assert!(all.insert(port), "{port} again after {n}");
        }
    }

    #[test]
    fn tokens_and_comparison() {
        let t = token().expect("token");
        assert_eq!(t.expose_secret().len(), 32);
        assert_ne!(t.expose_secret(), token().expect("another").expose_secret());
        assert!(same(b"abc", b"abc"));
        assert!(!same(b"abc", b"abd"));
        assert!(!same(b"abc", b"ab"));
    }
}
