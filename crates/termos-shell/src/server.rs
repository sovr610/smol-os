// SPDX-License-Identifier: GPL-3.0-or-later
//! The TermOS server: sessions, attached clients, the session socket and
//! the JSON-RPC control API (DECISIONS.md D-029 to D-032).
//!
//! The server is event-driven. Connection tasks (socket or in-process, via
//! [`Connector`]) feed an event channel; PTY output arrives on another; the
//! loop sleeps until one of them, a config change, a signal, or the
//! earliest deadline (desktop timers, frame pacing). Each client gets the
//! cells that changed since its last frame, and only once its previous
//! frame has been written (backpressure for slow links such as SSH).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use serde_json::{Value, json};
use termos_core::agents::{Act, Agents, Answer, Question, QuestionId, Row};
use termos_core::config::{Config, RestorePolicy};
use termos_core::container::Said;
use termos_core::ids::{ClientId, PaneId, PaneIds};
use termos_core::input::KeyEvent;
use termos_core::local::{self, LocalListener, LocalRead, LocalStream, LocalWrite, PeerId};
use termos_core::paths::Paths;
use termos_core::proto::{ClientMsg, FrameUpdate, ImagePlacement, PROTOCOL_VERSION, ServerMsg};
use termos_core::transport::{ClientEnd, read_line};
use termos_core::wire::{
    self, ConnKind, FrameDecoder, Hello, HelloReply, Message, Request, Response, RpcError, codes,
};
use termos_plugin::proto::{self, methods};
use termos_render::caps::{Caps, ImageProtocol};
use termos_render::cell::Cell;
use termos_render::diff::{Span, diff, full};
use termos_render::encode::CursorState;
use termos_render::graphics::{DEFAULT_CELL, Picture};
use termos_render::grid::{Grid, Rect};
use termos_term::pty::PtyEvent;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

use crate::attention::EventKind;
use crate::commands::{Command, CommandError};
use crate::desktop::reach::Reach;
use crate::desktop::{Desktop, DesktopOptions, InBox, Opening, PaneKind, SessionRequest};
use crate::held::{Caller, On, Reply, Waits};
use crate::images::ShownImage;
use crate::notify::Level;
use crate::permission::{Ask as Permission, Background};
use crate::plugins::{
    Cells, Holds, HostEvent, PluginHost, PluginSandbox, PluginView, PluginWindow, SharedView,
    to_cells, truncate_cells, valid_command,
};
use crate::snapshot::{self, SessionSnapshot};
use gate::{Admitted, Gate, Gates, Guest, Task};

pub(crate) mod gate;
mod outside;
mod waiting;

/// Minimum time between frames during output floods (~120 fps cap).
pub const FRAME_INTERVAL: Duration = Duration::from_millis(8);

/// Below this much pane output since the last frame (typing echo, prompts,
/// small updates) a frame is drawn immediately, even within the interval.
pub const SMALL_OUTPUT: usize = 4096;

/// How a server runs.
#[derive(Debug, Clone)]
pub struct ServerOptions {
    /// The server's name (`termos -L NAME`); names its snapshot directory.
    pub name: String,
    pub socket_path: PathBuf,
    pub paths: Paths,
    pub config_path: PathBuf,
    /// `$SHELL` from the environment.
    pub env_shell: Option<String>,
    /// The only uid allowed to connect (normally our own).
    pub allowed_peer: PeerId,
    /// Stop when the last session ends, as tmux does.
    pub exit_when_empty: bool,
    /// Handle SIGTERM, SIGINT and SIGHUP (the daemon does; tests do not).
    pub handle_signals: bool,
    /// Extra environment for every pane (tests set a predictable prompt).
    pub pane_env: Vec<(String, String)>,
    /// The list of agents: every session's panes write it, and the launcher's
    /// windows, which get the same one.
    pub agents: Agents,
    /// Opens agent windows (see [`DesktopOptions::launcher`]).
    pub launcher: Option<std::sync::Arc<dyn termos_core::app::Launcher>>,
    /// The sandbox for plugins (D-064); `None`: they run as they are.
    pub plugin_sandbox: Option<PluginSandbox>,
    /// Something here opens web pages (see [`DesktopOptions::browser`]).
    pub browser: bool,
    /// Told of the settings when they were loaded again: who works beside the
    /// desktops and follows them (D-184).
    pub on_config: Option<OnConfig>,
}

/// See [`ServerOptions::on_config`].
#[derive(Clone)]
pub struct OnConfig(pub Arc<dyn Fn(&Config) + Send + Sync>);

impl std::fmt::Debug for OnConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OnConfig(..)")
    }
}

impl ServerOptions {
    /// Defaults for server `name`: its socket under the runtime directory,
    /// our own uid, exit when empty, no signal handling.
    pub fn new(name: &str, paths: Paths, config_path: PathBuf) -> Self {
        Self {
            name: name.to_owned(),
            socket_path: paths.socket_path(name),
            paths,
            config_path,
            // On Windows $SHELL comes from Git Bash or MSYS and names a
            // path that cannot be started; the default shell applies.
            env_shell: std::env::var("SHELL").ok().filter(|_| cfg!(unix)),
            // Nobody can connect if our own identity is unknown.
            allowed_peer: PeerId::current().unwrap_or_else(|_| PeerId::nobody()),
            exit_when_empty: true,
            handle_signals: false,
            pane_env: Vec::new(),
            agents: Agents::default(),
            launcher: None,
            plugin_sandbox: None,
            browser: true,
            on_config: None,
        }
    }
}

/// Events from connection tasks into the server loop.
#[derive(Debug)]
enum Event {
    FrontendHello {
        hello: Hello,
        /// It only looks (D-184).
        watches: bool,
        reply: oneshot::Sender<Result<Attached, RpcError>>,
    },
    FrontendMsg {
        client: ClientId,
        msg: ClientMsg,
    },
    FrameWritten {
        client: ClientId,
    },
    Disconnected {
        client: ClientId,
    },
    Control {
        caller: Caller,
        /// `None`: from outside of any sandbox.
        guest: Option<Arc<Guest>>,
        req: Request,
        reply: oneshot::Sender<Option<Response>>,
    },
    /// `gate.open`, of a connection that holds the gate from then on.
    GateOpen {
        req: Request,
        reply: oneshot::Sender<Result<Gate, RpcError>>,
    },
    /// The gate of the window `pane` has closed: its program has ended, or
    /// its window.
    GateClosed {
        pane: PaneId,
        gate: u64,
        record: Option<String>,
    },
    /// What changed while programs were in the sandbox, for the user.
    Changed(Vec<String>),
    /// The client that sent this request went away before its answer, or
    /// asked too much more to be noticed when it does.
    CallerLeft(Caller),
    /// The list of agents changed, and somebody waits for one of them.
    Agents,
    PluginHello {
        /// At a plugin's own gate: whose it is.
        name: Option<String>,
        token: String,
        reply: oneshot::Sender<Result<PluginConn, RpcError>>,
    },
    PluginRequest {
        plugin: String,
        req: Request,
        reply: oneshot::Sender<Option<Response>>,
    },
    PluginGone {
        plugin: String,
        conn: u64,
    },
    /// A WASM widget drew something new or stopped.
    #[cfg(feature = "wasm-widgets")]
    Widgets,
    /// udev: a block device came or went (USB drives, D-124).
    Drive(termos_hw::drives::Uevent),
    /// The user answered an agent that is in no pane.
    Act(Act),
}

/// An admitted plugin connection: its name, connection id, and the lines
/// the server sends it.
type PluginConn = (String, u64, mpsc::UnboundedReceiver<String>);

/// A frontend admitted by the server.
#[derive(Debug)]
struct Attached {
    client: ClientId,
    session: String,
    rx: mpsc::UnboundedReceiver<ServerMsg>,
}

type SessionKey = u64;

/// Server-side state of one attached frontend.
struct Conn {
    session: SessionKey,
    /// It only looks: it gets the screen, and nothing it sends counts.
    watches: bool,
    tx: mpsc::UnboundedSender<ServerMsg>,
    caps: Caps,
    cols: u16,
    rows: u16,
    /// The client sent its binary `Hello` (size and capabilities).
    ready: bool,
    /// A frame was sent and not yet written to the client.
    busy: bool,
    frame_due: Option<Instant>,
    last_frame: Option<Instant>,
    cur: Grid,
    prev: Option<Grid>,
    sent_size: (u16, u16),
    last_cursor: Option<CursorState>,
    images: ClientImages,
    /// The version of the link table the client last got (D-118).
    links_sent: Option<u64>,
    /// What the terminal or the machine it runs on was told of the agents.
    told: outside::Told,
}

/// The pixel images a client has and shows.
#[derive(Debug, Default)]
struct ClientImages {
    /// Images uploaded to the client: (image key, width, height in pixels)
    /// → the id it knows them by.
    sent: HashMap<(u64, u32, u32), u32>,
    next_id: u32,
    /// What the client shows after its last frame.
    placed: Vec<ImagePlacement>,
}

/// Images uploaded but not shown that a client may keep (so switching
/// back to them costs nothing); beyond this they are freed.
const SPARE_IMAGES: usize = 8;

/// Largest piece of image data in one message.
const IMAGE_CHUNK: usize = 1024 * 1024;

/// Encoded image variants (PNG at one size), shared by all clients.
#[derive(Debug, Default)]
struct VariantCache {
    map: HashMap<(u64, u32, u32), Arc<Vec<u8>>>,
    order: VecDeque<(u64, u32, u32)>,
}

const VARIANT_CACHE: usize = 32;

/// The most pixels a picture is scaled to: a whole screen in 4K.
const MOST_PIXELS: u64 = 3840 * 2160;
/// The same for a client that only looks.
const MOST_WATCHED: u64 = 1920 * 1080;

/// By how much a picture of `size` has to be made smaller to have `most`
/// pixels at most.
fn smaller((w, h): (u32, u32), most: u64) -> f64 {
    let all = u64::from(w) * u64::from(h);
    if all <= most {
        1.0
    } else {
        (most as f64 / all as f64).sqrt()
    }
}

impl VariantCache {
    fn png(&mut self, key: u64, picture: &Picture, w: u32, h: u32) -> Arc<Vec<u8>> {
        let k = (key, w, h);
        if let Some(png) = self.map.get(&k) {
            return Arc::clone(png);
        }
        let png = Arc::new(picture.resize(w, h).to_png());
        self.map.insert(k, Arc::clone(&png));
        self.order.push_back(k);
        while self.order.len() > VARIANT_CACHE {
            if let Some(old) = self.order.pop_front() {
                self.map.remove(&old);
            }
        }
        png
    }
}

/// Works out the image part of `conn`'s next frame: uploads what it does
/// not have yet, frees what it no longer needs, and returns the new
/// placement list when it changed (or `force`). Sixel and iTerm2 images
/// that moved or went away left pixels behind: their cells are poisoned
/// in `conn.prev`, so the next diff paints over them.
fn update_images(
    conn: &mut Conn,
    shown: Vec<ShownImage>,
    cache: &mut VariantCache,
    visible: (u16, u16),
    force: bool,
) -> Option<Vec<ImagePlacement>> {
    let cell = conn.caps.cell_px.unwrap_or(DEFAULT_CELL);
    let screen = Rect::new(0, 0, visible.0, visible.1);
    let mut placements = Vec::new();
    let mut live = HashSet::new();
    for img in shown {
        let (w, h) = (
            u32::from(img.place.cols) * cell.width,
            u32::from(img.place.rows) * cell.height,
        );
        // Kitty's protocol scales itself, and so does a page in a browser.
        // What a client says of its cells must not cost the others time.
        let most = if conn.watches {
            MOST_WATCHED
        } else {
            MOST_PIXELS
        };
        let part = match img.protocol {
            ImageProtocol::Kitty => smaller((w, h), most),
            _ => 1.0,
        };
        let sized = |n: u32| ((f64::from(n) * part) as u32).max(1);
        let scaled = |n: u32| (f64::from(n) * part) as u32;
        let (w, h) = (sized(w), sized(h));
        let id = match conn.images.sent.get(&(img.key, w, h)) {
            Some(id) => *id,
            None => {
                let png = cache.png(img.key, &img.picture, w, h);
                conn.images.next_id = conn.images.next_id.wrapping_add(1).max(1);
                let id = conn.images.next_id;
                let chunks: Vec<&[u8]> = png.chunks(IMAGE_CHUNK).collect();
                let n = chunks.len();
                for (i, chunk) in chunks.into_iter().enumerate() {
                    let _ = conn.tx.send(ServerMsg::ImageData {
                        id,
                        chunk: chunk.to_vec(),
                        last: i + 1 == n,
                    });
                }
                conn.images.sent.insert((img.key, w, h), id);
                id
            }
        };
        live.insert(id);
        match img.protocol {
            ImageProtocol::Kitty => {
                for piece in &img.pieces {
                    let p = piece.intersect(&screen);
                    if p.is_empty() {
                        continue;
                    }
                    placements.push(ImagePlacement {
                        image: id,
                        protocol: img.protocol,
                        x: p.x,
                        y: p.y,
                        cols: p.w,
                        rows: p.h,
                        src: [
                            // Non-negative: pieces lie within the image.
                            scaled((i32::from(p.x) - img.place.x).unsigned_abs() * cell.width),
                            scaled((i32::from(p.y) - img.place.y).unsigned_abs() * cell.height),
                            sized(u32::from(p.w) * cell.width),
                            sized(u32::from(p.h) * cell.height),
                        ],
                    });
                }
            }
            // Whole images only; one cut off by a smaller terminal is left
            // out.
            _ => {
                if let Some(rect) = img.place.rect().filter(|r| r.intersect(&screen) == *r) {
                    placements.push(ImagePlacement {
                        image: id,
                        protocol: img.protocol,
                        x: rect.x,
                        y: rect.y,
                        cols: rect.w,
                        rows: rect.h,
                        src: [0, 0, w, h],
                    });
                }
            }
        }
    }
    if conn.images.sent.len() > live.len() + SPARE_IMAGES {
        let tx = &conn.tx;
        conn.images.sent.retain(|_, id| {
            let keep = live.contains(id);
            if !keep {
                let _ = tx.send(ServerMsg::ImageFree { id: *id });
            }
            keep
        });
    }
    if placements == conn.images.placed && !force {
        return None;
    }
    if let Some(prev) = conn.prev.as_mut() {
        for old in &conn.images.placed {
            if old.protocol != ImageProtocol::Kitty && !placements.contains(old) {
                prev.poison(Rect::new(old.x, old.y, old.cols, old.rows));
            }
        }
    }
    conn.images.placed.clone_from(&placements);
    Some(placements)
}

impl Conn {
    fn schedule(&mut self, due: Instant) {
        self.frame_due = Some(self.frame_due.map_or(due, |d| d.min(due)));
    }

    /// The next frame is a full redraw, as soon as possible.
    fn redraw(&mut self) {
        self.prev = None;
        self.schedule(Instant::now());
    }
}

struct SessionEntry {
    desktop: Desktop,
    created: SystemTime,
    last_used: Instant,
    /// When the debounced snapshot is due (D-033).
    snapshot_due: Option<Instant>,
    /// The session name of the snapshot file last written.
    saved_as: Option<String>,
}

/// The startup restore question (`restore = "ask"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ask {
    /// Nothing to ask (or already answered).
    No,
    /// Ask the first client that attaches.
    Pending,
    /// Asked in this session; its own snapshot waits for the answer.
    Asked(SessionKey),
}

fn stopping() -> RpcError {
    RpcError::new(codes::INTERNAL_ERROR, "the server is stopping")
}

fn hello_reply(kind: ConnKind, session: Option<String>) -> HelloReply {
    HelloReply {
        version: kind.version(),
        server: format!("termos {}", env!("CARGO_PKG_VERSION")),
        pid: std::process::id(),
        session,
    }
}

/// A client of [`Connector::frontend`]. Dropped, it is detached.
#[derive(Debug)]
pub struct Frontend {
    pub session: String,
    /// What the server sends. The next frame comes after [`Frontend::shown`].
    pub rx: mpsc::UnboundedReceiver<ServerMsg>,
    client: ClientId,
    events: mpsc::UnboundedSender<Event>,
}

impl Frontend {
    pub fn send(&self, msg: ClientMsg) {
        let client = self.client;
        let _ = self.events.send(Event::FrontendMsg { client, msg });
    }

    /// The last frame is on the screen.
    pub fn shown(&self) {
        let client = self.client;
        let _ = self.events.send(Event::FrameWritten { client });
    }
}

impl Drop for Frontend {
    fn drop(&mut self) {
        let client = self.client;
        let _ = self.events.send(Event::Disconnected { client });
    }
}

/// Lets connection tasks, tests and embedders talk to a running server.
#[derive(Debug, Clone)]
pub struct Connector {
    events: mpsc::UnboundedSender<Event>,
    /// Who speaks through it, at a gate.
    guest: Option<Arc<Guest>>,
}

impl Connector {
    async fn attach_raw(&self, hello: Hello, watches: bool) -> Result<Attached, RpcError> {
        let (tx, rx) = oneshot::channel();
        self.events
            .send(Event::FrontendHello {
                hello,
                watches,
                reply: tx,
            })
            .map_err(|_| stopping())?;
        rx.await.map_err(|_| stopping())?
    }

    /// Attaches a frontend without a socket (tests, embedding). The
    /// returned [`ClientEnd`] behaves like a socket connection, including
    /// frame backpressure.
    pub async fn attach(&self, hello: Hello) -> Result<(HelloReply, ClientEnd), RpcError> {
        let att = self.attach_raw(hello, false).await?;
        let client = att.client;
        let reply = hello_reply(ConnKind::Frontend, Some(att.session));
        let (user_tx, mut user_rx) = mpsc::unbounded_channel::<ClientMsg>();
        let (to_user_tx, to_user_rx) = mpsc::unbounded_channel::<ServerMsg>();
        let events = self.events.clone();
        tokio::spawn(async move {
            while let Some(msg) = user_rx.recv().await {
                if events.send(Event::FrontendMsg { client, msg }).is_err() {
                    return;
                }
            }
            let _ = events.send(Event::Disconnected { client });
        });
        let events = self.events.clone();
        let mut server_rx = att.rx;
        tokio::spawn(async move {
            while let Some(msg) = server_rx.recv().await {
                let is_frame = matches!(msg, ServerMsg::Frame(_));
                if to_user_tx.send(msg).is_err() {
                    break;
                }
                if is_frame {
                    let _ = events.send(Event::FrameWritten { client });
                }
            }
        });
        Ok((
            reply,
            ClientEnd {
                tx: user_tx,
                rx: to_user_rx,
            },
        ))
    }

    /// Attaches a frontend that says itself when it has shown a frame: one
    /// across a network (D-184). `watches`: it only looks. Nobody on the
    /// socket can ask for that, nor need to: who gets there may do all.
    pub async fn frontend(&self, hello: Hello, watches: bool) -> Result<Frontend, RpcError> {
        let att = self.attach_raw(hello, watches).await?;
        Ok(Frontend {
            session: att.session,
            rx: att.rx,
            client: att.client,
            events: self.events.clone(),
        })
    }

    /// Handles one JSON-RPC request; `None` for notifications.
    pub async fn control(&self, req: Request) -> Option<Response> {
        self.request(Caller::fresh(), req).await.ok().flatten()
    }

    /// Sends a request; its answer comes when the server has one.
    fn request(&self, caller: Caller, req: Request) -> oneshot::Receiver<Option<Response>> {
        let (tx, rx) = oneshot::channel();
        let ev = Event::Control {
            caller,
            guest: self.guest.clone(),
            req,
            reply: tx,
        };
        if let Err(mpsc::error::SendError(Event::Control { req, reply, .. })) = self.events.send(ev)
        {
            Reply::new(caller, &req, reply).send(Err(stopping()));
        }
        rx
    }

    /// Calls a control method and returns its result.
    pub async fn call(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        match self.control(Request::new(1, method, Some(params))).await {
            Some(resp) => resp.into_result(),
            None => Err(stopping()),
        }
    }

    /// Opens a gate, which is there as long as what this gives.
    async fn open_gate(&self, req: Request) -> Result<Gate, RpcError> {
        let (tx, rx) = oneshot::channel();
        self.events
            .send(Event::GateOpen { req, reply: tx })
            .map_err(|_| stopping())?;
        rx.await.map_err(|_| stopping())?
    }

    async fn plugin_hello(&self, token: String) -> Result<PluginConn, RpcError> {
        let (tx, rx) = oneshot::channel();
        let name = match self.guest.as_deref() {
            Some(Guest::Plugin(name)) => Some(name.clone()),
            _ => None,
        };
        let reply = tx;
        self.events
            .send(Event::PluginHello { name, token, reply })
            .map_err(|_| stopping())?;
        rx.await.map_err(|_| stopping())?
    }

    async fn plugin_request(&self, plugin: &str, req: Request) -> Option<Response> {
        let id = req.id.clone();
        let (tx, rx) = oneshot::channel();
        let ev = Event::PluginRequest {
            plugin: plugin.to_owned(),
            req,
            reply: tx,
        };
        if self.events.send(ev).is_err() {
            return id.map(|id| Response::err(id, stopping()));
        }
        rx.await.ok().flatten()
    }
}

/// The session server.
pub struct Server {
    opts: ServerOptions,
    config: Config,
    sessions: BTreeMap<SessionKey, SessionEntry>,
    next_session: SessionKey,
    clients: BTreeMap<ClientId, Conn>,
    next_client: u64,
    pane_ids: PaneIds,
    /// What was copied in any session (D-050).
    clipboard: termos_core::clipboard::SharedClipboard,
    pty_tx: mpsc::Sender<PtyEvent>,
    pty_rx: mpsc::Receiver<PtyEvent>,
    events_tx: mpsc::UnboundedSender<Event>,
    events_rx: mpsc::UnboundedReceiver<Event>,
    reload_rx: Option<mpsc::UnboundedReceiver<()>>,
    plugins: PluginHost,
    /// The running WASM widgets and the config they started from; `None`
    /// while none is configured, so no engine exists (D-051).
    #[cfg(feature = "wasm-widgets")]
    widgets: Option<(
        crate::wasm::WidgetHost,
        std::collections::BTreeMap<String, termos_core::config::WidgetConfig>,
    )>,
    host_rx: mpsc::UnboundedReceiver<HostEvent>,
    /// Notices for the next session created (startup problems).
    notices: Vec<(Level, String)>,
    /// Saved sessions not restored (yet).
    saved: Vec<SessionSnapshot>,
    ask: Ask,
    shutdown: Option<String>,
    started: SystemTime,
    known_names: Vec<String>,
    variants: VariantCache,
    /// Control requests that are answered later.
    waits: Waits,
    waiting: waiting::Waiting,
    /// What agents without a pane ask.
    background: Background,
    /// `None`: nothing listens, as in some tests.
    gates: Option<Gates>,
}

impl std::fmt::Debug for Server {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Server")
            .field("name", &self.opts.name)
            .field("sessions", &self.sessions.len())
            .field("clients", &self.clients.len())
            .finish_non_exhaustive()
    }
}

fn unix_secs(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Session names: 1 to 64 characters, no `/`, `:` or control characters,
/// not starting with `$` (reserved for ids such as `$1`).
pub fn valid_session_name(name: &str) -> Result<(), RpcError> {
    let bad = name.trim().is_empty()
        || name.chars().count() > 64
        || name.starts_with('$')
        || name
            .chars()
            .any(|c| c.is_control() || matches!(c, '/' | ':'));
    if bad {
        Err(RpcError::invalid_params(format!(
            "invalid session name `{name}` (1 to 64 characters, no `/`, `:` or control characters, not starting with `$`)"
        )))
    } else {
        Ok(())
    }
}

/// Keeps a frame within a client's visible size.
fn crop(spans: Vec<Span>, cols: u16, rows: u16) -> Vec<Span> {
    spans
        .into_iter()
        .filter(|s| s.row < rows && s.col < cols)
        .map(|mut s| {
            let max = usize::from(cols - s.col);
            if s.cells.len() > max {
                s.cells.truncate(max);
                // Half of a wide character cannot be shown.
                if let Some(last) = s.cells.last_mut()
                    && last.width == 2
                {
                    *last = Cell::blank(last.style);
                }
            }
            s
        })
        .collect()
}

#[derive(Deserialize)]
struct TargetParams {
    #[serde(default)]
    session: Option<String>,
}

/// `agent.ask`.
#[derive(Deserialize)]
struct Asked {
    #[serde(flatten)]
    ask: Permission,
    #[serde(default)]
    session: Option<String>,
}

impl Server {
    pub fn new(opts: ServerOptions, config: Config) -> Self {
        let (pty_tx, pty_rx) = mpsc::channel(1024);
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let (host_tx, host_rx) = mpsc::unbounded_channel();
        let plugins = PluginHost::new(opts.paths.plugins_dir(), host_tx);
        let clipboard = termos_core::clipboard::ClipboardHistory::shared(config.clipboard.history);
        let tell = events_tx.clone();
        let background =
            Background::new(&opts.agents, move |act| tell.send(Event::Act(act)).is_ok());
        Self {
            opts,
            config,
            sessions: BTreeMap::new(),
            next_session: 1,
            clients: BTreeMap::new(),
            next_client: 1,
            pane_ids: PaneIds::new(),
            clipboard,
            pty_tx,
            pty_rx,
            events_tx,
            events_rx,
            reload_rx: None,
            plugins,
            #[cfg(feature = "wasm-widgets")]
            widgets: None,
            host_rx,
            notices: Vec::new(),
            saved: Vec::new(),
            ask: Ask::No,
            shutdown: None,
            started: SystemTime::now(),
            known_names: Vec::new(),
            variants: VariantCache::default(),
            waits: Waits::default(),
            waiting: waiting::Waiting::default(),
            background,
            gates: None,
        }
    }

    /// Delivers config-file change notifications (hot reload).
    pub fn set_reload(&mut self, rx: mpsc::UnboundedReceiver<()>) {
        self.reload_rx = Some(rx);
    }

    /// Shows `text` in the next session created (startup problems such as
    /// a broken config file).
    pub fn notice(&mut self, level: Level, text: impl Into<String>) {
        self.notices.push((level, text.into()));
    }

    pub fn options(&self) -> &ServerOptions {
        &self.opts
    }

    pub fn connector(&self) -> Connector {
        Connector {
            events: self.events_tx.clone(),
            guest: None,
        }
    }

    /// Binds the session socket (mode 0600 in a 0700 directory), replacing a
    /// stale socket file but refusing to start beside a live server.
    pub fn bind(&self) -> io::Result<LocalListener> {
        LocalListener::bind(&self.opts.socket_path)
    }

    // ----- sessions ---------------------------------------------------

    fn find_session(&self, name: &str) -> Option<SessionKey> {
        if let Some(id) = name.strip_prefix('$').and_then(|n| n.parse::<u64>().ok()) {
            return self.sessions.contains_key(&id).then_some(id);
        }
        self.sessions
            .iter()
            .find(|(_, e)| e.desktop.name() == name)
            .map(|(k, _)| *k)
    }

    fn most_recent(&self) -> Option<SessionKey> {
        self.sessions
            .iter()
            .max_by_key(|(_, e)| e.last_used)
            .map(|(k, _)| *k)
    }

    fn target(&self, name: Option<&str>) -> Result<SessionKey, RpcError> {
        match name {
            Some(n) => self
                .find_session(n)
                .ok_or_else(|| RpcError::not_found(format!("no session named `{n}`"))),
            None => self
                .most_recent()
                .ok_or_else(|| RpcError::not_found("there are no sessions")),
        }
    }

    fn free_name(&self) -> String {
        if self.find_session("main").is_none() {
            return "main".into();
        }
        (1..=u32::MAX)
            .map(|n| n.to_string())
            .find(|n| self.find_session(n).is_none())
            .unwrap_or_else(|| "session".into())
    }

    fn session_name(&self, key: SessionKey) -> String {
        self.sessions
            .get(&key)
            .map(|e| e.desktop.name().to_owned())
            .unwrap_or_default()
    }

    /// Creates a session with one shell. Without a name it is `main`, or
    /// else the first free number.
    pub fn create_session(
        &mut self,
        name: Option<&str>,
        cwd: Option<&str>,
    ) -> Result<SessionKey, RpcError> {
        let name = match name {
            Some(n) => {
                valid_session_name(n)?;
                if self.find_session(n).is_some() {
                    return Err(RpcError::invalid_params(format!(
                        "a session named `{n}` already exists"
                    )));
                }
                n.to_owned()
            }
            None => self.free_name(),
        };
        let key = self.next_session;
        let mut opts = self.desktop_options(key, name);
        opts.cwd = cwd.map(PathBuf::from).filter(|c| c.is_dir());
        let desktop = Desktop::new(opts, self.config.clone(), self.pty_tx.clone(), 80, 24)
            .map_err(|e| {
                RpcError::new(codes::INTERNAL_ERROR, format!("cannot start a shell: {e}"))
            })?;
        self.next_session += 1;
        self.insert_session(key, desktop);
        Ok(key)
    }

    fn desktop_options(&self, key: SessionKey, name: String) -> DesktopOptions {
        DesktopOptions {
            cwd: None,
            session_name: name,
            browser: self.opts.browser,
            config_path: self.opts.config_path.clone(),
            paths: self.opts.paths.clone(),
            env_shell: self.opts.env_shell.clone(),
            pane_ids: self.pane_ids.clone(),
            clipboard: std::sync::Arc::clone(&self.clipboard),
            agents: self.opts.agents.clone(),
            termos_exe: None,
            launcher: self.opts.launcher.clone(),
            server_socket: Some(self.opts.socket_path.clone()),
            // The real server reads the machine's battery; test servers do
            // not, so a laptop's tests see what CI sees.
            power: self.opts.handle_signals,
            // Lets `termos msg`, `ls` and `detach` inside a pane find us
            // (D-029; supersedes D-027's pid-only value).
            pane_env: std::iter::once((
                "TERMOS".into(),
                format!(
                    "{},{},${key}",
                    self.opts.socket_path.display(),
                    std::process::id()
                ),
            ))
            .chain(self.opts.pane_env.iter().cloned())
            .collect(),
        }
    }

    fn insert_session(&mut self, key: SessionKey, mut desktop: Desktop) {
        for (level, text) in self.notices.drain(..) {
            desktop.post(level, text);
        }
        desktop.set_plugin_ui(self.plugins.status_widgets(), self.plugins.commands());
        self.sessions.insert(
            key,
            SessionEntry {
                desktop,
                created: SystemTime::now(),
                last_used: Instant::now(),
                snapshot_due: None,
                saved_as: None,
            },
        );
        self.sync_plugins(false);
        self.sync_widgets();
    }

    // ----- snapshots and restore (D-033) -------------------------------

    fn snapshot_dir(&self) -> PathBuf {
        self.opts.paths.sessions_dir(&self.opts.name)
    }

    /// Reads the snapshots an earlier server left and applies the restore
    /// policy.
    fn load_saved(&mut self) {
        let (snaps, errors) = snapshot::load_all(&self.snapshot_dir());
        for e in errors {
            tracing::warn!("{e}");
            self.notices.push((Level::Warn, e));
        }
        self.saved = snaps;
        if self.saved.is_empty() {
            return;
        }
        match self.config.session.restore {
            RestorePolicy::Always => {
                let (_, failed) = self.restore_saved(None, None);
                self.report_failed(None, &failed);
            }
            RestorePolicy::Ask => self.ask = Ask::Pending,
            RestorePolicy::Never => {}
        }
    }

    /// "Restore session main saved at 14:02".
    fn restore_question(&self) -> String {
        let newest = self.saved.iter().map(|s| s.saved_at).max().unwrap_or(0);
        let when = snapshot::describe_time(newest);
        match self.saved.as_slice() {
            [one] => format!("Restore session {} saved at {when}", one.name),
            many => {
                let names: Vec<&str> = many.iter().map(|s| s.name.as_str()).collect();
                format!(
                    "Restore {} saved sessions ({}) from {when}",
                    many.len(),
                    names.join(", ")
                )
            }
        }
    }

    /// A name for a restored session: its own if free, else `name-2`, ….
    fn restored_name(&self, name: &str) -> String {
        if valid_session_name(name).is_err() {
            return self.free_name();
        }
        if self.find_session(name).is_none() {
            return name.to_owned();
        }
        (2..=u32::MAX)
            .map(|n| format!("{name}-{n}"))
            .find(|n| self.find_session(n).is_none())
            .unwrap_or_else(|| self.free_name())
    }

    /// Restores the saved sessions (all, or those in `names`). A snapshot
    /// named like the `in_place` session replaces it (the session that
    /// asked the startup question); other name clashes get a new name.
    /// Returns the restored names and the failures.
    fn restore_saved(
        &mut self,
        in_place: Option<SessionKey>,
        names: Option<&[String]>,
    ) -> (Vec<String>, Vec<String>) {
        let (todo, keep): (Vec<SessionSnapshot>, Vec<SessionSnapshot>) =
            std::mem::take(&mut self.saved)
                .into_iter()
                .partition(|s| names.is_none_or(|n| n.contains(&s.name)));
        self.saved = keep;
        let mut restored = Vec::new();
        let mut failed = Vec::new();
        for snap in todo {
            let replace = in_place.filter(|k| {
                self.sessions
                    .get(k)
                    .is_some_and(|e| e.desktop.name() == snap.name)
            });
            let (key, name) = match replace {
                Some(k) => (k, snap.name.clone()),
                None => (self.next_session, self.restored_name(&snap.name)),
            };
            let opts = self.desktop_options(key, name.clone());
            match Desktop::from_snapshot(opts, self.config.clone(), self.pty_tx.clone(), &snap) {
                Ok((mut desktop, skipped)) => {
                    desktop.post(
                        Level::Info,
                        format!(
                            "restored session {name} (saved at {})",
                            snapshot::describe_time(snap.saved_at)
                        ),
                    );
                    if !skipped.is_empty() {
                        desktop.post(
                            Level::Warn,
                            format!("not restarted: {}", skipped.join(", ")),
                        );
                    }
                    match replace {
                        Some(k) => self.replace_session(k, desktop),
                        None => {
                            self.next_session += 1;
                            self.insert_session(key, desktop);
                        }
                    }
                    tracing::info!("restored session {name}");
                    restored.push(name);
                }
                Err(e) => {
                    tracing::warn!("cannot restore session {}: {e}", snap.name);
                    failed.push(format!("{}: {e}", snap.name));
                }
            }
        }
        (restored, failed)
    }

    fn report_failed(&mut self, key: Option<SessionKey>, failed: &[String]) {
        if failed.is_empty() {
            return;
        }
        let text = format!("could not restore {}", failed.join("; "));
        match key.and_then(|k| self.sessions.get_mut(&k)) {
            Some(e) => e.desktop.post(Level::Error, text),
            None => self.notices.push((Level::Error, text)),
        }
    }

    /// Swaps a session's desktop for `desktop`; attached clients stay and
    /// see the new one.
    fn replace_session(&mut self, key: SessionKey, desktop: Desktop) {
        let mut hellos = Vec::new();
        for (id, conn) in self.clients.iter_mut().filter(|(_, c)| c.session == key) {
            conn.redraw();
            if conn.ready {
                hellos.push((
                    *id,
                    ClientMsg::Hello {
                        version: PROTOCOL_VERSION,
                        caps: conn.caps.clone(),
                        cols: conn.cols,
                        rows: conn.rows,
                    },
                ));
            }
        }
        let (status, commands) = (self.plugins.status_widgets(), self.plugins.commands());
        if let Some(e) = self.sessions.get_mut(&key) {
            let mut old = std::mem::replace(&mut e.desktop, desktop);
            old.end("replaced by its saved state");
            // What the server told the old desktop, the new one needs too.
            e.desktop.set_plugin_ui(status, commands);
            e.desktop.set_known_sessions(self.known_names.clone());
            e.last_used = Instant::now();
            for (id, hello) in hellos {
                e.desktop.handle_client(id, hello);
            }
        }
    }

    /// Writes a session's snapshot now.
    fn save_snapshot(&mut self, key: SessionKey) {
        let dir = self.snapshot_dir();
        let Some(e) = self.sessions.get_mut(&key) else {
            return;
        };
        e.snapshot_due = None;
        let snap = e.desktop.snapshot();
        if let Some(old) = e.saved_as.as_ref().filter(|o| **o != snap.name)
            && let Err(err) = snapshot::remove(&dir, old)
        {
            tracing::warn!("cannot remove the old snapshot of {old}: {err}");
        }
        // Only panes whose programs have ended: there is nothing to bring
        // back.
        if snap.panes.is_empty() {
            if let Err(err) = snapshot::remove(&dir, &snap.name) {
                tracing::warn!("cannot remove the snapshot of {}: {err}", snap.name);
            }
            e.saved_as = None;
            return;
        }
        match snapshot::save(&dir, &snap) {
            Ok(_) => e.saved_as = Some(snap.name),
            Err(err) => tracing::warn!("cannot save session {}: {err}", snap.name),
        }
    }

    /// Debounces snapshots after structural changes and writes those due.
    fn snapshots(&mut self) {
        let now = Instant::now();
        let delay = Duration::from_millis(self.config.session.snapshot_delay_ms);
        for e in self.sessions.values_mut() {
            if e.desktop.take_layout_changed() {
                e.snapshot_due.get_or_insert(now + delay);
            }
        }
        let due: Vec<SessionKey> = self
            .sessions
            .iter()
            .filter(|(k, e)| {
                self.ask != Ask::Asked(**k) && e.snapshot_due.is_some_and(|d| d <= now)
            })
            .map(|(k, _)| *k)
            .collect();
        for k in due {
            self.save_snapshot(k);
        }
    }

    fn resolve_frontend(&mut self, hello: &Hello) -> Result<SessionKey, RpcError> {
        match &hello.session {
            Some(name) => match self.find_session(name) {
                Some(k) => Ok(k),
                None if hello.create => self.create_session(Some(name), hello.cwd.as_deref()),
                None => Err(RpcError::not_found(format!("no session named `{name}`"))),
            },
            None => match self.most_recent() {
                Some(k) => Ok(k),
                None if hello.create => self.create_session(None, hello.cwd.as_deref()),
                None => Err(RpcError::not_found(
                    "there are no sessions; start one with `termos`",
                )),
            },
        }
    }

    /// Moves a client to another session.
    fn move_client(&mut self, client: ClientId, to: SessionKey) {
        // Who looks was let in to this session, and no other.
        let Some(conn) = self.clients.get_mut(&client).filter(|c| !c.watches) else {
            return;
        };
        let from = conn.session;
        conn.session = to;
        conn.redraw();
        let hello = conn.ready.then(|| ClientMsg::Hello {
            version: PROTOCOL_VERSION,
            caps: conn.caps.clone(),
            cols: conn.cols,
            rows: conn.rows,
        });
        if from != to
            && let Some(e) = self.sessions.get_mut(&from)
        {
            e.desktop.detach_client(client);
        }
        if let Some(e) = self.sessions.get_mut(&to) {
            e.last_used = Instant::now();
            if let Some(h) = hello {
                e.desktop.handle_client(client, h);
                e.desktop.was_moved_here(client);
            }
        }
    }

    fn remove_client(&mut self, client: ClientId) {
        let Some(conn) = self.clients.remove(&client) else {
            return;
        };
        if let Some(e) = self.sessions.get_mut(&conn.session) {
            e.desktop.detach_client(client);
        }
        // The restore question left with its last viewer: ask the next
        // client instead, and let the session be saved meanwhile.
        if self.ask == Ask::Asked(conn.session) && !self.is_used(conn.session) {
            self.ask = Ask::Pending;
        }
    }

    /// Sends a message; `Detached` and `Exit` also drop the client.
    fn send(&mut self, client: ClientId, msg: ServerMsg) {
        let ends = matches!(msg, ServerMsg::Detached { .. } | ServerMsg::Exit { .. });
        // A notice, a link or the clipboard is the user's.
        if let Some(conn) = self.clients.get(&client)
            && (ends || !conn.watches)
        {
            let _ = conn.tx.send(msg);
        }
        if ends {
            self.remove_client(client);
        }
    }

    /// Whether somebody who can answer is in this session.
    fn is_used(&self, key: SessionKey) -> bool {
        self.clients
            .values()
            .any(|c| c.session == key && !c.watches)
    }

    /// Who a command from the control socket acts as: never one that only
    /// looks (D-184).
    fn newest_client(&self, key: SessionKey) -> Option<ClientId> {
        let all = self.clients.iter();
        all.filter(|(_, c)| c.session == key && !c.watches)
            .map(|(id, _)| *id)
            .max()
    }

    fn clients_of(&self, key: SessionKey) -> Vec<ClientId> {
        self.clients
            .iter()
            .filter(|(_, c)| c.session == key)
            .map(|(id, _)| *id)
            .collect()
    }

    // ----- the loop ---------------------------------------------------

    /// Runs until stopped (`server.kill`, a signal, or the last session
    /// ending when `exit_when_empty`). Serves `listener` if given and
    /// removes the socket file on the way out. Returns why it stopped.
    pub async fn run(mut self, listener: Option<LocalListener>) -> String {
        let owns_socket = listener.is_some();
        let accept = listener.map(|mut l| {
            let connector = self.connector();
            let allowed = self.opts.allowed_peer.clone();
            tokio::spawn(async move {
                loop {
                    match l.accept().await {
                        Ok(stream) => {
                            tokio::spawn(handle_conn(stream, connector.clone(), allowed.clone()));
                        }
                        Err(e) => {
                            // Out of descriptors and the like: back off
                            // instead of spinning.
                            tracing::warn!("accept failed: {e}");
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                    }
                }
            })
        });
        if owns_socket {
            let allowed = self.opts.allowed_peer.clone();
            let gates = Gates::new(self.opts.paths.clone(), self.connector(), allowed);
            gates.sweep();
            self.plugins.set_gates(gates.clone());
            self.gates = Some(gates);
            // Of a TermOS that was killed.
            self.look_for_changes(None);
        }
        self.load_saved();
        #[cfg(windows)]
        if termos_term::pty::bundled_conpty() {
            tracing::info!("pictures from programs in panes: on (the ConPTY beside termos.exe)");
        } else {
            tracing::info!(
                "pictures from programs in panes: off, the system's ConPTY drops them \
                 (the Windows zip's conpty.dll and OpenConsole.exe beside termos.exe turn them on)"
            );
        }
        let mut signals = if self.opts.handle_signals {
            Signals::new()
        } else {
            None
        };
        // USB drives coming and going (D-124): the real server only, as
        // with signals; elsewhere than Linux there is nothing to hear.
        if self.opts.handle_signals && cfg!(target_os = "linux") {
            let tx = self.events_tx.clone();
            if let Err(e) = termos_hw::drives::listen(move |ev| tx.send(Event::Drive(ev)).is_ok()) {
                tracing::info!("no USB drive events: {e}");
            }
        }
        let reason = loop {
            self.pump();
            if let Some(r) = self.shutdown.take() {
                break r;
            }
            let timer = self.next_deadline();
            tokio::select! {
                Some(ev) = self.events_rx.recv() => self.on_event(ev),
                Some(ev) = self.pty_rx.recv() => {
                    self.on_pty(ev);
                    // Drain what is already queued so a burst becomes one
                    // frame.
                    let begun = Instant::now();
                    while begun.elapsed() < FRAME_INTERVAL
                        && let Ok(ev) = self.pty_rx.try_recv()
                    {
                        self.on_pty(ev);
                    }
                    // A program can print faster than this is read. Then
                    // everybody else has a turn too: the user's keys, and
                    // the tasks that read them.
                    if begun.elapsed() >= FRAME_INTERVAL {
                        tokio::task::yield_now().await;
                    }
                }
                Some(ev) = self.host_rx.recv() => self.on_host(ev),
                r = recv_reload(&mut self.reload_rx) => match r {
                    Some(()) => self.reload_config(),
                    None => self.reload_rx = None,
                },
                sig = recv_signal(&mut signals) => {
                    self.shutdown = Some(format!("stopped by {sig}"));
                }
                () = sleep_until(timer) => {
                    let now = Instant::now();
                    for e in self.sessions.values_mut() {
                        e.desktop.on_timer(now);
                    }
                    self.look_at_waited(now);
                    self.settle_waits();
                    let mut late = Vec::new();
                    self.waits.answer(|w| {
                        w.is_due(now).then(|| {
                            late.extend(w.on.question());
                            Ok(w.ended("timeout"))
                        })
                    });
                    for e in self.sessions.values_mut() {
                        late.iter().for_each(|id| e.desktop.held_too_long(*id));
                    }
                }
            }
        };
        tracing::info!("server stopping: {reason}");
        // Sessions still running survive in their snapshots, except one
        // whose restore question is unanswered: its old snapshot stays.
        let keys: Vec<SessionKey> = self.sessions.keys().copied().collect();
        for k in keys {
            if self.ask != Ask::Asked(k) {
                self.save_snapshot(k);
            }
        }
        #[cfg(windows)]
        if let Some(s) = &mut signals {
            s.saved();
        }
        self.waits.answer(|_| Some(Err(stopping())));
        // Before their last message.
        for e in self.sessions.values_mut() {
            e.desktop.keep_all_unsent();
        }
        self.deliver();
        let ids: Vec<ClientId> = self.clients.keys().copied().collect();
        for c in ids {
            self.send(
                c,
                ServerMsg::Exit {
                    reason: format!("the server stopped ({reason})"),
                },
            );
        }
        for e in self.sessions.values_mut() {
            e.desktop.end(&reason);
        }
        if let Some(a) = accept {
            a.abort();
        }
        if owns_socket {
            local::remove_endpoint(&self.opts.socket_path);
        }
        // Let connection tasks flush the last messages.
        tokio::time::sleep(Duration::from_millis(50)).await;
        reason
    }

    fn reload_config(&mut self) {
        if let Ok(c) = Config::load(&self.opts.config_path) {
            self.config = c;
            if let Some(OnConfig(f)) = &self.opts.on_config {
                f(&self.config);
            }
        }
        for e in self.sessions.values_mut() {
            e.desktop.reload_config();
        }
        self.sync_plugins(true);
        self.sync_widgets();
    }

    // ----- WASM widgets (D-051) -------------------------------------------

    /// Starts, restarts or stops the WASM widgets to match `[widgets]`.
    #[cfg(feature = "wasm-widgets")]
    fn sync_widgets(&mut self) {
        let wanted = &self.config.widgets;
        if self.widgets.as_ref().is_some_and(|(_, c)| c == wanted) {
            return;
        }
        // Dropping the host stops its thread.
        self.widgets = None;
        if wanted.is_empty() {
            self.push_widgets();
            return;
        }
        let base = self
            .opts
            .config_path
            .parent()
            .map(std::path::Path::to_owned)
            .unwrap_or_default();
        let tx = self.events_tx.clone();
        match crate::wasm::WidgetHost::start(wanted, &base, move || {
            let _ = tx.send(Event::Widgets);
        }) {
            Ok(host) => self.widgets = Some((host, wanted.clone())),
            Err(e) => self.post_everywhere(Level::Error, &format!("widgets did not start: {e}")),
        }
        self.push_widgets();
    }

    #[cfg(not(feature = "wasm-widgets"))]
    fn sync_widgets(&mut self) {
        if !self.config.widgets.is_empty() {
            self.post_everywhere(
                Level::Warn,
                "[widgets] is set, but this TermOS was built without WASM widgets (the wasm-widgets feature)",
            );
        }
    }

    /// Gives every desktop the widgets' drawings and shows their problems.
    #[cfg(feature = "wasm-widgets")]
    fn push_widgets(&mut self) {
        let (drawn, problems) = match &self.widgets {
            Some((host, _)) => (host.drawn(), host.take_problems()),
            None => (Vec::new(), Vec::new()),
        };
        for e in self.sessions.values_mut() {
            e.desktop.set_wasm_widgets(drawn.clone());
        }
        for p in problems {
            self.post_everywhere(Level::Warn, &p);
        }
    }

    // ----- programs in the sandbox (D-166) --------------------------------

    /// `gate.open {pane, preset, cli, account?, folder, record?}`: the program
    /// that is about to start in a terminal pane is in the sandbox. `preset`:
    /// its name in the config; `cli`: which CLI that is.
    fn open_gate(&mut self, req: &Request) -> Result<Gate, RpcError> {
        #[derive(Deserialize)]
        struct P {
            pane: u64,
            preset: String,
            cli: String,
            #[serde(default)]
            account: Option<String>,
            folder: PathBuf,
            #[serde(default)]
            record: Option<String>,
        }
        let p: P = req.params_as()?;
        let gates = self.gates.as_ref();
        let gates = gates.ok_or_else(|| RpcError::not_found("this server has no socket"))?;
        let pane = PaneId(p.pane);
        let key = self.session_with(None, Some(p.pane))?;
        let guest = Guest::Window(gate::Window {
            pane,
            cli: p.cli.clone(),
            account: p.account,
            folder: p.folder.clone(),
        });
        let gate = gates
            .open(guest, None)
            .map_err(|e| RpcError::new(codes::INTERNAL_ERROR, e.to_string()))?;
        let program = InBox::begins(gate.n, p.preset, p.cli, p.folder);
        let desktop = self.sessions.get_mut(&key).map(|e| &mut e.desktop);
        if !desktop.is_some_and(|d| d.box_begins(pane, program)) {
            return Err(RpcError::invalid_params(format!(
                "no program runs in {pane} that could have a gate"
            )));
        }
        let events = self.events_tx.clone();
        let record = p.record;
        Ok(gate.tells(gate::Closed {
            events,
            pane,
            record,
        }))
    }

    /// Compares the files that a sandboxed program could change with what they
    /// were: of the box `record`, or of all whose windows are gone.
    fn look_for_changes(&self, record: Option<String>) {
        let Some(launcher) = self.opts.launcher.clone() else {
            return;
        };
        let events = self.events_tx.clone();
        // It reads files, and waits for the box to be gone.
        tokio::task::spawn_blocking(move || {
            let said = launcher.boxes_ended(record.as_deref());
            if !said.is_empty() {
                let _ = events.send(Event::Changed(said));
            }
        });
    }

    // ----- plugins (D-034) ------------------------------------------------

    /// Shows `text` in every session (or the next one created).
    fn post_everywhere(&mut self, level: Level, text: &str) {
        if self.sessions.is_empty() {
            self.notices.push((level, text.to_owned()));
        }
        for e in self.sessions.values_mut() {
            e.desktop.post(level, text);
        }
    }

    /// Starts and stops plugins to match `[plugins] enabled`. Plugins start
    /// with the first session, so they have somewhere to open windows.
    fn sync_plugins(&mut self, retry: bool) {
        if self.sessions.is_empty() {
            return;
        }
        let sandbox = self
            .opts
            .plugin_sandbox
            .clone()
            .filter(|_| self.config.plugins.sandbox);
        self.plugins
            .set_sandbox(self.opts.paths.state_dir.join("plugins"), sandbox);
        let (problems, closed) = self.plugins.sync(&self.config.plugins.enabled, retry);
        self.close_windows(&closed);
        for p in problems {
            tracing::warn!("{p}");
            self.post_everywhere(Level::Warn, &p);
        }
        self.push_plugin_ui();
    }

    /// Gives every desktop the current plugin widgets and commands.
    fn push_plugin_ui(&mut self) {
        let status = self.plugins.status_widgets();
        let commands = self.plugins.commands();
        for e in self.sessions.values_mut() {
            e.desktop.set_plugin_ui(status.clone(), commands.clone());
        }
    }

    fn close_windows(&mut self, ids: &[PaneId]) {
        for id in ids {
            if let Some(e) = self.sessions.values_mut().find(|e| e.desktop.has_pane(*id)) {
                e.desktop.kill_pane(*id);
            }
        }
    }

    fn on_host(&mut self, ev: HostEvent) {
        let (plugin, method, params) = match ev {
            HostEvent::Key {
                plugin,
                window,
                key,
            } => (
                plugin,
                methods::WINDOW_KEY,
                json!({"window": window.0, "key": key.to_string()}),
            ),
            HostEvent::Mouse {
                plugin,
                window,
                kind,
                x,
                y,
            } => (
                plugin,
                methods::WINDOW_MOUSE,
                json!({"window": window.0, "kind": kind, "x": x, "y": y}),
            ),
            HostEvent::Resize {
                plugin,
                window,
                cols,
                rows,
            } => (
                plugin,
                methods::WINDOW_RESIZE,
                json!({"window": window.0, "cols": cols, "rows": rows}),
            ),
            HostEvent::Closed { plugin, window } => {
                // Only windows the plugin still knows about (not ones it
                // closed itself, nor those of a plugin that went away).
                let known = self
                    .plugins
                    .plugins
                    .get_mut(&plugin)
                    .is_some_and(|st| st.windows.remove(&window).is_some());
                if !known {
                    return;
                }
                (plugin, methods::WINDOW_CLOSED, json!({"window": window.0}))
            }
            HostEvent::Exited {
                plugin,
                generation,
                status,
            } => {
                if let Some(closed) = self.plugins.exited(&plugin, generation) {
                    tracing::warn!("plugin {plugin} exited ({status})");
                    self.close_windows(&closed);
                    self.push_plugin_ui();
                    let all = &self.plugins.plugins;
                    if !all.get(&plugin).is_some_and(|st| st.refused) {
                        self.post_everywhere(
                            Level::Warn,
                            &format!("plugin {plugin} exited ({status})"),
                        );
                    }
                }
                return;
            }
            HostEvent::Holds(holds) => {
                let all = self.plugins.plugins.iter();
                let sandboxed = all.filter(|(_, st)| st.sandboxed);
                let names: Vec<&str> = sandboxed.map(|(n, _)| n.as_str()).collect();
                let notice = holds.notice(&names).filter(|_| !names.is_empty());
                self.plugins.holds = Some(holds);
                if let Some(text) = notice {
                    tracing::warn!("{text}");
                    self.post_everywhere(Level::Warn, &text);
                }
                return;
            }
            HostEvent::Helper {
                plugin,
                generation,
                said,
            } => {
                let mut all = self.plugins.plugins.iter_mut();
                let Some((_, st)) =
                    all.find(|(n, st)| **n == plugin && st.generation == generation)
                else {
                    return;
                };
                let holds = match said {
                    Said::Opens(folder) => {
                        self.post_everywhere(
                            Level::Info,
                            &format!(
                                "plugin {plugin} waits: Windows opens {folder} to its sandbox. That can take minutes, once."
                            ),
                        );
                        return;
                    }
                    Said::Held => Holds::Full,
                    Said::NotHeld(why) => Holds::No(why),
                    Said::Refused(why) => {
                        st.refused = true;
                        let text = format!("plugin {plugin} is not started: {why}.");
                        self.post_everywhere(Level::Warn, &text);
                        return;
                    }
                };
                let notice = holds.notice(&[&plugin]);
                st.holds = Some(holds);
                if let Some(text) = notice {
                    self.post_everywhere(Level::Warn, &text);
                }
                return;
            }
        };
        if let Some(st) = self.plugins.plugins.get(&plugin) {
            // Input for a window the plugin no longer has is dropped.
            let known = params["window"]
                .as_u64()
                .is_some_and(|w| st.windows.contains_key(&PaneId(w)))
                || method == methods::WINDOW_CLOSED;
            if known {
                st.notify(method, params);
            }
        }
    }

    /// Runs a plugin command (`<plugin>.<name>`) on behalf of `session`.
    fn invoke_plugin_command(&mut self, full: &str, session: Option<String>) -> bool {
        let Some((plugin, name)) = full.split_once('.') else {
            return false;
        };
        match self.plugins.plugins.get(plugin) {
            Some(st) if st.commands.contains_key(name) => {
                st.notify(
                    methods::COMMAND_INVOKED,
                    json!({"name": name, "session": session}),
                );
                true
            }
            _ => false,
        }
    }

    /// One request from a connected plugin, checked against its manifest.
    fn plugin_request(&mut self, plugin: &str, req: &Request) -> Result<Value, RpcError> {
        /// Bounds what one plugin can make the server hold.
        const MAX_WINDOWS: usize = 16;
        const MAX_LINES: usize = 1000;
        const MAX_LINE_WIDTH: usize = 1000;
        let perms = self
            .plugins
            .plugins
            .get(plugin)
            .map(|st| st.manifest.permissions)
            .ok_or_else(|| RpcError::not_found(format!("plugin {plugin} is not running")))?;
        let need = |allowed: bool, what: &str, key: &str| {
            if allowed {
                Ok(())
            } else {
                Err(RpcError::forbidden(format!(
                    "plugin {plugin} may not {what}: add `{key} = true` under [permissions] in its plugin.toml"
                )))
            }
        };
        let lines = |ls: &[termos_plugin::Line]| -> Vec<Cells> {
            ls.iter()
                .take(MAX_LINES)
                .map(|l| truncate_cells(to_cells(l), MAX_LINE_WIDTH))
                .collect()
        };
        let clean_title =
            |t: &str| -> String { t.chars().filter(|c| !c.is_control()).take(64).collect() };
        match req.method.as_str() {
            methods::WINDOW_OPEN => {
                need(perms.windows, "open windows", "windows")?;
                let p: proto::WindowOpen = req.params_as()?;
                let open = self
                    .plugins
                    .plugins
                    .get(plugin)
                    .map_or(0, |st| st.windows.len());
                if open >= MAX_WINDOWS {
                    return Err(RpcError::invalid_params(format!(
                        "a plugin may have at most {MAX_WINDOWS} windows"
                    )));
                }
                let key = self.target(p.session.as_deref())?;
                let view: SharedView = Arc::new(Mutex::new(PluginView {
                    title: clean_title(&p.title),
                    lines: lines(&p.lines),
                }));
                let events = self.plugins.events();
                let shared = view.clone();
                let e = self
                    .sessions
                    .get_mut(&key)
                    .ok_or_else(|| RpcError::not_found("no such session"))?;
                let id = e
                    .desktop
                    .open_window_with(|id| Box::new(PluginWindow::new(plugin, id, shared, events)));
                if let Some(st) = self.plugins.plugins.get_mut(plugin) {
                    st.windows.insert(id, view);
                }
                Ok(json!({"window": id.0}))
            }
            methods::WINDOW_DRAW => {
                need(perms.windows, "draw windows", "windows")?;
                let p: proto::WindowDraw = req.params_as()?;
                let id = PaneId(p.window);
                let view = self
                    .plugins
                    .plugins
                    .get(plugin)
                    .and_then(|st| st.windows.get(&id))
                    .cloned()
                    .ok_or_else(|| {
                        RpcError::not_found(format!("plugin {plugin} has no window {}", p.window))
                    })?;
                {
                    let mut v = view.lock().unwrap_or_else(PoisonError::into_inner);
                    v.lines = lines(&p.lines);
                    if let Some(t) = &p.title {
                        v.title = clean_title(t);
                    }
                }
                if let Some(e) = self.sessions.values_mut().find(|e| e.desktop.has_pane(id)) {
                    e.desktop.touch();
                }
                Ok(json!({}))
            }
            methods::WINDOW_CLOSE => {
                need(perms.windows, "close windows", "windows")?;
                let p: proto::WindowRef = req.params_as()?;
                let id = PaneId(p.window);
                let owned = self
                    .plugins
                    .plugins
                    .get_mut(plugin)
                    .is_some_and(|st| st.windows.remove(&id).is_some());
                if !owned {
                    return Err(RpcError::not_found(format!(
                        "plugin {plugin} has no window {}",
                        p.window
                    )));
                }
                self.close_windows(&[id]);
                Ok(json!({}))
            }
            methods::STATUS_SET => {
                need(perms.status, "show a status widget", "status")?;
                let p: proto::StatusSet = req.params_as()?;
                let cells = p.text.map(|l| truncate_cells(to_cells(&l), 40));
                let changed = match self.plugins.plugins.get_mut(plugin) {
                    Some(st) if st.status != cells => {
                        st.status = cells;
                        true
                    }
                    _ => false,
                };
                if changed {
                    self.push_plugin_ui();
                }
                Ok(json!({}))
            }
            methods::COMMAND_REGISTER => {
                need(perms.commands, "add commands", "commands")?;
                let p: proto::CommandRegister = req.params_as()?;
                let full = valid_command(plugin, &p.name).map_err(RpcError::invalid_params)?;
                let description: String = p
                    .description
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(80)
                    .collect();
                if let Some(st) = self.plugins.plugins.get_mut(plugin) {
                    if st.commands.len() >= 64 && !st.commands.contains_key(&p.name) {
                        return Err(RpcError::invalid_params(
                            "a plugin may register at most 64 commands",
                        ));
                    }
                    st.commands.insert(p.name, description);
                }
                self.push_plugin_ui();
                Ok(json!({"command": full}))
            }
            methods::NOTIFY_SEND => {
                need(perms.notify, "post notifications", "notify")?;
                let p: proto::NotifySend = req.params_as()?;
                let level = match p.level.as_deref() {
                    None | Some("info") => Level::Info,
                    Some("warn" | "warning") => Level::Warn,
                    Some("error") => Level::Error,
                    Some(other) => {
                        return Err(RpcError::invalid_params(format!(
                            "unknown level `{other}` (info, warn, error)"
                        )));
                    }
                };
                let text: String = p
                    .text
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(200)
                    .collect();
                self.post_everywhere(level, &format!("{plugin}: {text}"));
                Ok(json!({}))
            }
            methods::HELLO => Err(RpcError::new(
                codes::INVALID_REQUEST,
                "this connection already said hello",
            )),
            other => Err(RpcError::new(
                codes::METHOD_NOT_FOUND,
                format!("unknown plugin method `{other}`"),
            )),
        }
    }

    fn next_deadline(&self) -> Option<Instant> {
        let desktops = self
            .sessions
            .values()
            .filter_map(|e| e.desktop.next_deadline());
        let frames = self
            .clients
            .values()
            .filter(|c| c.ready && !c.busy)
            .filter_map(|c| c.frame_due);
        let snapshots = self
            .sessions
            .iter()
            .filter(|(k, _)| self.ask != Ask::Asked(**k))
            .filter_map(|(_, e)| e.snapshot_due);
        let outside = self.clients.values().filter_map(|c| c.told.due());
        desktops
            .chain(outside)
            .chain(frames)
            .chain(snapshots)
            .chain(self.waits.deadline())
            .chain(self.waiting.deadline())
            .min()
    }

    fn on_pty(&mut self, ev: PtyEvent) {
        let id = match &ev {
            PtyEvent::Output(id, _) | PtyEvent::Exited(id, _) | PtyEvent::Wake(id) => *id,
        };
        let ended = match &ev {
            PtyEvent::Exited(_, status) => Some(*status),
            PtyEvent::Output(..) | PtyEvent::Wake(_) => None,
        };
        if ended.is_some() {
            self.look_for_text(id);
        }
        if let Some(e) = self.sessions.values_mut().find(|e| e.desktop.has_pane(id)) {
            e.desktop.on_pty(ev);
            match ended {
                Some(status) => self.waiting.ended(id, status),
                None => self.waited_output(id),
            }
        }
    }

    fn on_event(&mut self, ev: Event) {
        match ev {
            Event::FrontendHello {
                hello,
                watches,
                reply,
            } => {
                let result = self.resolve_frontend(&hello);
                let result = result.map(|key| self.admit(key, watches));
                if let Err(Ok(att)) = reply.send(result) {
                    // The connection went away before the reply.
                    self.remove_client(att.client);
                }
            }
            Event::FrontendMsg { client, msg } => {
                let Some(conn) = self.clients.get_mut(&client) else {
                    return;
                };
                if conn.watches {
                    // It says what it can show, and nothing else of it counts.
                    if let ClientMsg::Hello { caps, .. } = msg {
                        conn.caps = caps.clone();
                        conn.ready = true;
                        conn.redraw();
                        if let Some(e) = self.sessions.get_mut(&conn.session) {
                            e.desktop.watch(client, &caps);
                        }
                    }
                    return;
                }
                match &msg {
                    ClientMsg::Hello {
                        caps, cols, rows, ..
                    } => {
                        conn.caps = caps.clone();
                        conn.cols = (*cols).max(1);
                        conn.rows = (*rows).max(1);
                        conn.ready = true;
                        conn.redraw();
                    }
                    ClientMsg::Resize { cols, rows } => {
                        conn.cols = (*cols).max(1);
                        conn.rows = (*rows).max(1);
                        conn.redraw();
                    }
                    _ => {}
                }
                let key = conn.session;
                if matches!(msg, ClientMsg::Bye) {
                    // A display that went (D-128): as if it disconnected.
                    self.remove_client(client);
                    return;
                }
                let hello = matches!(msg, ClientMsg::Hello { .. });
                let question = (hello && self.ask == Ask::Pending && !self.saved.is_empty())
                    .then(|| self.restore_question());
                if let Some(e) = self.sessions.get_mut(&key) {
                    e.last_used = Instant::now();
                    e.desktop.handle_client(client, msg);
                    if let Some(q) = question {
                        e.desktop.ask_restore(client, &q);
                        self.ask = Ask::Asked(key);
                    }
                }
            }
            Event::FrameWritten { client } => {
                if let Some(c) = self.clients.get_mut(&client) {
                    c.busy = false;
                }
            }
            Event::Disconnected { client } => self.remove_client(client),
            Event::PluginHello { name, token, reply } => {
                let result = self
                    .plugins
                    .connect(name.as_deref(), &token)
                    .ok_or_else(|| {
                        RpcError::forbidden(
                            "unknown plugin token, or the plugin is already connected",
                        )
                    });
                if let Ok((name, _, _)) = &result {
                    tracing::info!("plugin {name} connected");
                }
                if let Err(Ok((name, conn, _))) = reply.send(result) {
                    self.plugins.disconnected(&name, conn);
                }
            }
            Event::PluginRequest { plugin, req, reply } => {
                let id = req.id.clone();
                let result = self.plugin_request(&plugin, &req);
                let resp = id.map(|id| match result {
                    Ok(v) => Response::ok(id, v),
                    Err(e) => Response::err(id, e),
                });
                let _ = reply.send(resp);
            }
            #[cfg(feature = "wasm-widgets")]
            Event::Widgets => self.push_widgets(),
            Event::Drive(ev) => {
                for e in self.sessions.values_mut() {
                    e.desktop.drive_event(&ev);
                }
            }
            Event::PluginGone { plugin, conn } => {
                let closed = self.plugins.disconnected(&plugin, conn);
                self.close_windows(&closed);
                self.push_plugin_ui();
            }
            Event::GateOpen { req, reply } => {
                // Without somebody to hold it, it closes again.
                let _ = reply.send(self.open_gate(&req));
            }
            Event::GateClosed { pane, gate, record } => {
                for e in self.sessions.values_mut() {
                    e.desktop.box_ends(pane, gate);
                }
                if record.is_some() {
                    self.look_for_changes(record);
                }
            }
            Event::Changed(said) => {
                for text in said {
                    tracing::warn!("{text}");
                    self.post_everywhere(Level::Warn, &text);
                }
            }
            Event::Act(act) => {
                if let Act::Answer(id, answer) = act {
                    self.answer_in_background(id, answer);
                }
            }
            Event::Control {
                caller,
                guest,
                req,
                reply,
            } => self.answer_request(guest.as_deref(), req, |req| Reply::new(caller, req, reply)),
            Event::CallerLeft(caller) => self.waits.left(caller),
            // The list has changed: who waits for an agent is seen to next.
            Event::Agents => {}
        }
    }

    /// Answers a request, or keeps it for later. What `guest` may not ask is
    /// refused before anything looks at it.
    fn answer_request(
        &mut self,
        guest: Option<&Guest>,
        req: Request,
        reply: impl FnOnce(&Request) -> Reply,
    ) {
        let reply = reply(&req);
        let rules = &self.config.agents.termos_mcp;
        let admitted = guest.map(|g| gate::admit(g, rules, req.clone()));
        let (req, how) = match admitted {
            None => (req, gate::Shown::AsIs),
            Some(Ok(Admitted::Ask(req, how))) => (req, how),
            Some(Ok(Admitted::Say(v))) => return reply.send(Ok(v)),
            Some(Err(e)) => return reply.send(Err(e)),
        };
        match req.method.as_str() {
            "agent.ask" => return self.agent_asks(&req, reply),
            "agent.reach" => return self.asks_to_reach(&req, reply),
            "helper.ask" => return self.helper_asked(&req, reply),
            "helper.wait" => return self.helper_waited(&req, reply),
            _ => {}
        }
        match self.wait_for(&req) {
            Some(Ok((on, limit))) => {
                self.watch(&on);
                self.waits.add(on, limit, reply);
            }
            Some(Err(e)) => reply.send(Err(e)),
            None => reply.send(self.control(&req).map(|v| gate::shown(how, v))),
        }
    }

    /// Registers a frontend on session `key`.
    fn admit(&mut self, key: SessionKey, watches: bool) -> Attached {
        let client = ClientId(self.next_client);
        self.next_client += 1;
        let (tx, rx) = mpsc::unbounded_channel();
        self.clients.insert(
            client,
            Conn {
                session: key,
                watches,
                tx,
                caps: Caps::default(),
                cols: 80,
                rows: 24,
                ready: false,
                busy: false,
                frame_due: None,
                last_frame: None,
                cur: Grid::new(1, 1),
                prev: None,
                sent_size: (0, 0),
                last_cursor: None,
                links_sent: None,
                told: outside::Told::default(),
                images: ClientImages::default(),
            },
        );
        let session = match self.sessions.get_mut(&key) {
            Some(e) => {
                if !watches {
                    e.last_used = Instant::now();
                }
                e.desktop.name().to_owned()
            }
            None => String::new(),
        };
        tracing::info!("{client} attached to session {session}");
        Attached {
            client,
            session,
            rx,
        }
    }

    /// Delivers what the desktops produced, handles session requests and
    /// ended sessions, and draws the frames that are due.
    fn pump(&mut self) {
        // Requests can produce more output (a moved client is greeted, a
        // failed switch posts a notification): settle, with a bound.
        for _ in 0..4 {
            if !self.deliver() {
                break;
            }
        }
        let names: Vec<String> = self
            .sessions
            .values()
            .map(|e| e.desktop.name().to_owned())
            .collect();
        if names != self.known_names {
            for e in self.sessions.values_mut() {
                e.desktop.set_known_sessions(names.clone());
            }
            self.known_names = names;
        }
        self.settle_asks();
        for e in self.sessions.values_mut() {
            e.desktop.list_agents();
        }
        self.settle_waits();
        self.tell_outside();
        self.snapshots();
        self.schedule_frames();
        self.draw_due_frames();
    }

    /// One round of outbox delivery and request handling. Returns whether
    /// anything happened.
    fn deliver(&mut self) -> bool {
        let mut requests = Vec::new();
        let mut ended = Vec::new();
        let mut outgoing = Vec::new();
        for (key, entry) in &mut self.sessions {
            for (to, msg) in entry.desktop.take_outbox() {
                outgoing.push((*key, to, msg));
            }
            requests.extend(entry.desktop.take_requests().into_iter().map(|r| (*key, r)));
            if let Some(r) = entry.desktop.quit_reason() {
                ended.push((*key, r.to_owned()));
            }
        }
        let busy = !(requests.is_empty() && ended.is_empty() && outgoing.is_empty());
        for (key, to, msg) in outgoing {
            match to {
                Some(c) => self.send(c, msg),
                None => {
                    for c in self.clients_of(key) {
                        self.send(c, msg.clone());
                    }
                }
            }
        }
        for (key, req) in requests {
            self.on_request(key, req);
        }
        for (key, reason) in ended {
            self.end_session(key, &reason);
        }
        busy
    }

    /// Schedules frames for the clients of sessions that changed.
    fn schedule_frames(&mut self) {
        let now = Instant::now();
        let mut changed = Vec::new();
        for (key, e) in &mut self.sessions {
            if e.desktop.take_dirty() {
                changed.push((*key, e.desktop.pending_output()));
            }
        }
        for (key, pending) in changed {
            for conn in self.clients.values_mut().filter(|c| c.session == key) {
                // Draw now, unless this is a flood and the last frame was
                // less than an interval ago.
                let due = match conn.last_frame {
                    Some(t) if pending >= SMALL_OUTPUT => (t + FRAME_INTERVAL).max(now),
                    _ => now,
                };
                conn.schedule(due);
            }
        }
    }

    fn on_request(&mut self, origin: SessionKey, req: SessionRequest) {
        match req {
            SessionRequest::Switch { client, to } => match self.find_session(&to) {
                Some(k) => self.move_client(client, k),
                None => self.post_to_client(client, &format!("no session named `{to}`")),
            },
            SessionRequest::Cycle { client, forward } => {
                let keys: Vec<SessionKey> = self.sessions.keys().copied().collect();
                if let Some(cur) = self.clients.get(&client).map(|c| c.session)
                    && let Some(pos) = keys.iter().position(|k| *k == cur)
                {
                    let n = keys.len();
                    let next = if forward {
                        keys[(pos + 1) % n]
                    } else {
                        keys[(pos + n - 1) % n]
                    };
                    if next != cur {
                        self.move_client(client, next);
                    }
                }
            }
            SessionRequest::New { client } => match self.create_session(None, None) {
                Ok(k) => self.move_client(client, k),
                Err(e) => self.post_to_client(client, &e.message),
            },
            SessionRequest::Rename { from, to } => {
                let Some(k) = self.find_session(&from) else {
                    return;
                };
                let problem = match valid_session_name(&to) {
                    Err(e) => Some(e.message),
                    Ok(()) if self.find_session(&to).is_some_and(|o| o != k) => {
                        Some(format!("a session named `{to}` already exists"))
                    }
                    Ok(()) => None,
                };
                if let Some(e) = self.sessions.get_mut(&k) {
                    match problem {
                        Some(p) => e.desktop.post(Level::Warn, p),
                        None => e.desktop.rename(to),
                    }
                }
            }
            SessionRequest::RestoreSaved { from_question } => {
                let in_place = (from_question && self.ask == Ask::Asked(origin)).then_some(origin);
                if self.ask == Ask::Asked(origin) {
                    self.ask = Ask::No;
                }
                let (restored, failed) = self.restore_saved(in_place, None);
                self.report_failed(Some(origin), &failed);
                if restored.is_empty()
                    && failed.is_empty()
                    && let Some(e) = self.sessions.get_mut(&origin)
                {
                    e.desktop
                        .post(Level::Info, "there are no saved sessions to restore");
                }
            }
            SessionRequest::SearchAll { client } => {
                // Every session's panes, the asking one first (D-118).
                let mut texts = self
                    .sessions
                    .get(&origin)
                    .map(|e| e.desktop.search_texts())
                    .unwrap_or_default();
                for (k, e) in &self.sessions {
                    if *k != origin {
                        texts.extend(e.desktop.search_texts());
                    }
                }
                if let Some(e) = self.sessions.get_mut(&origin) {
                    e.desktop.open_search_for(client, texts);
                }
            }
            SessionRequest::PowerOff(what) => {
                // Every session is saved first: the machine's restart ends
                // the server like any other program.
                let keys: Vec<SessionKey> = self.sessions.keys().copied().collect();
                for k in keys {
                    if self.ask != Ask::Asked(k) {
                        self.save_snapshot(k);
                    }
                }
                crate::desktop::power::run_system(&[what.verb()]);
            }
            SessionRequest::Reveal { client, hit } => match self.find_session(&hit.session) {
                Some(k) => {
                    self.move_client(client, k);
                    if let Some(e) = self.sessions.get_mut(&k) {
                        e.desktop.reveal_for(client, &hit);
                    }
                }
                None => {
                    self.post_to_client(client, &format!("the session {} has ended", hit.session))
                }
            },
            SessionRequest::Show { client, to } => match self.find_session(&to.session) {
                Some(k) => {
                    self.move_client(client, k);
                    if let Some(e) = self.sessions.get_mut(&k) {
                        e.desktop.show_for(client, to.pane);
                    }
                }
                None => {
                    self.post_to_client(client, &format!("the session {} has ended", to.session))
                }
            },
            SessionRequest::WidgetClick { name, column } => {
                #[cfg(feature = "wasm-widgets")]
                if let Some((host, _)) = &self.widgets {
                    host.click(&name, column);
                }
                #[cfg(not(feature = "wasm-widgets"))]
                let _ = (name, column);
            }
            SessionRequest::PluginCommand { name } => {
                let session = self
                    .sessions
                    .get(&origin)
                    .map(|e| e.desktop.name().to_owned());
                if !self.invoke_plugin_command(&name, session)
                    && let Some(e) = self.sessions.get_mut(&origin)
                {
                    e.desktop
                        .post(Level::Warn, format!("plugin command {name} is gone"));
                }
            }
            SessionRequest::RestoreDeclined => {
                if self.ask == Ask::Asked(origin) {
                    self.ask = Ask::No;
                    if let Some(e) = self.sessions.get_mut(&origin) {
                        e.desktop.post(
                            Level::Info,
                            "saved sessions kept: restore them with the session.restore command or `termos restore`",
                        );
                    }
                }
            }
        }
    }

    fn post_to_client(&mut self, client: ClientId, text: &str) {
        if let Some(key) = self.clients.get(&client).map(|c| c.session)
            && let Some(e) = self.sessions.get_mut(&key)
        {
            e.desktop.post(Level::Warn, text);
        }
    }

    /// A session ended: its clients move to the most recently used other
    /// session, or exit if there is none.
    fn end_session(&mut self, key: SessionKey, reason: &str) {
        let Some(entry) = self.sessions.remove(&key) else {
            return;
        };
        let name = entry.desktop.name().to_owned();
        let saved_as = entry.saved_as.clone();
        drop(entry);
        tracing::info!("session {name} ended: {reason}");
        // Ended on purpose: its snapshot goes too (D-033).
        let dir = self.snapshot_dir();
        for n in saved_as.iter().chain(std::iter::once(&name)) {
            if let Err(e) = snapshot::remove(&dir, n) {
                tracing::warn!("cannot remove the snapshot of {n}: {e}");
            }
        }
        if self.ask == Ask::Asked(key) {
            self.ask = Ask::No;
        }
        if self.sessions.is_empty() && self.opts.exit_when_empty && self.shutdown.is_none() {
            self.shutdown = Some("no sessions are left".into());
        }
        let fallback = self.most_recent();
        for c in self.clients_of(key) {
            // Who looks at a session does not get to see another one.
            let watches = self.clients.get(&c).is_some_and(|c| c.watches);
            match fallback.filter(|_| !watches) {
                Some(k) => {
                    self.move_client(c, k);
                    if let Some(e) = self.sessions.get_mut(&k) {
                        e.desktop
                            .post(Level::Info, format!("session {name} ended ({reason})"));
                    }
                }
                None => self.send(
                    c,
                    ServerMsg::Exit {
                        reason: reason.to_owned(),
                    },
                ),
            }
        }
    }

    fn draw_due_frames(&mut self) {
        let now = Instant::now();
        let due: Vec<ClientId> = self
            .clients
            .iter()
            .filter(|(_, c)| c.ready && !c.busy && c.frame_due.is_some_and(|d| d <= now))
            .map(|(id, _)| *id)
            .collect();
        for client in due {
            self.draw(client);
        }
    }

    fn draw(&mut self, client: ClientId) {
        let Some(conn) = self.clients.get_mut(&client) else {
            return;
        };
        let Some(entry) = self.sessions.get_mut(&conn.session) else {
            return;
        };
        // The link table goes on from the last frame, so the ids of links
        // still on screen stay the same (D-118).
        if let Some(prev) = &conn.prev
            && prev.links().version() != conn.cur.links().version()
        {
            conn.cur.links_mut().clone_from(prev.links());
        }
        let cursor = entry.desktop.render(client, &mut conn.cur);
        let (grid_cols, grid_rows) = (conn.cur.cols(), conn.cur.rows());
        let visible = if conn.watches {
            (grid_cols, grid_rows)
        } else {
            (grid_cols.min(conn.cols), grid_rows.min(conn.rows))
        };
        let incremental = conn.sent_size == visible
            && conn
                .prev
                .as_ref()
                .is_some_and(|p| p.cols() == grid_cols && p.rows() == grid_rows);
        // Images first: moving a Sixel image changes which cells the diff
        // must repaint. A full redraw erases the screen, images included.
        let shown = entry.desktop.pixel_images(client);
        let images = update_images(conn, shown, &mut self.variants, visible, !incremental);
        let (spans, clear) = match &conn.prev {
            Some(prev) if incremental => (diff(prev, &conn.cur), false),
            _ => (full(&conn.cur), true),
        };
        let spans = crop(spans, visible.0, visible.1);
        let cursor = cursor.filter(|c| c.x < visible.0 && c.y < visible.1);
        let version = conn.cur.links().version();
        let links = (clear || conn.links_sent != Some(version)).then(|| {
            conn.links_sent = Some(version);
            conn.cur.links().entries()
        });
        if clear
            || !spans.is_empty()
            || cursor != conn.last_cursor
            || images.is_some()
            || links.is_some()
        {
            let frame = FrameUpdate {
                cols: visible.0,
                rows: visible.1,
                clear,
                spans,
                cursor,
                images,
                links,
            };
            if conn.tx.send(ServerMsg::Frame(frame)).is_ok() {
                conn.busy = true;
            }
        }
        conn.last_cursor = cursor;
        conn.sent_size = visible;
        match &mut conn.prev {
            Some(prev) if incremental => std::mem::swap(prev, &mut conn.cur),
            _ => conn.prev = Some(conn.cur.clone()),
        }
        conn.frame_due = None;
        conn.last_frame = Some(Instant::now());
    }

    // ----- questions of agents ------------------------------------------

    /// `agent.ask`: a CLI's hook tells what the CLI asks. Where the user can
    /// answer it from the list, the hook hears of it when they have; else at
    /// once that nobody will.
    fn agent_asks(&mut self, req: &Request, reply: Reply) {
        let held = req.params_as::<Asked>().and_then(|p| {
            let room = self.waits.has_room() && !reply.is_for_nobody();
            let limit = p.ask.limit();
            let id = match p.ask.pane {
                Some(pane) => {
                    let key = self.session_with(p.session.as_deref(), Some(pane))?;
                    let e = self.sessions.get_mut(&key);
                    let e = e.ok_or_else(|| RpcError::not_found("no such session"))?;
                    let asked = e.desktop.agent_asks(&p.ask, room);
                    asked.map_err(RpcError::not_found)?
                }
                None if room && self.config.agents.answer_from_center => {
                    let id = self.background.asks(&p.ask);
                    if id.is_some() {
                        self.post_everywhere(Level::Warn, &p.ask.notice());
                    }
                    id
                }
                None => None,
            };
            Ok(id.map(|id| (On::Answer(id), limit)))
        });
        match held {
            Ok(Some((on, limit))) => self.waits.add(on, Some(limit), reply),
            Ok(None) => reply.send(Ok(json!({ "state": "not-held" }))),
            Err(e) => reply.send(Err(e)),
        }
    }

    /// `helper.ask {pane, prompt, kind, title?, to?, cwd?}`: the agent in a
    /// pane hands a task to another CLI (D-179). The user is asked by who runs
    /// it.
    fn helper_asked(&mut self, req: &Request, reply: Reply) {
        #[derive(Deserialize)]
        struct P {
            pane: u64,
            prompt: String,
            kind: String,
            #[serde(default)]
            title: String,
            #[serde(default)]
            to: Option<String>,
            #[serde(default)]
            cwd: Option<PathBuf>,
            /// Said by its gate ([`gate`]).
            #[serde(default)]
            boxed: bool,
            #[serde(default)]
            within: Option<PathBuf>,
        }
        let asked = req.params_as::<P>().and_then(|p| {
            let pane = PaneId(p.pane);
            let key = self.session_with(None, Some(p.pane))?;
            let e = self.sessions.get(&key);
            let e = e.ok_or_else(|| RpcError::not_found("no such session"))?;
            let (place, folder) = e.desktop.where_is(pane);
            let folder = p.cwd.filter(|d| d.is_absolute()).or(folder);
            let folder =
                folder.ok_or_else(|| RpcError::invalid_params("that pane is in no folder"))?;
            let rows = self.opts.agents.rows();
            let here = rows.iter().find(|r| {
                !matches!(r.kind, termos_core::agents::Kind::Task { .. })
                    && r.place.as_ref().is_some_and(|at| at.pane == pane)
            });
            Ok(termos_core::app::HelperAsk {
                pane,
                place,
                cli: here.map(|r| r.who.clone()),
                boxed: p.boxed,
                folder,
                within: p.within,
                to: p.to,
                kind: p.kind,
                title: p.title,
                prompt: p.prompt,
            })
        });
        match asked {
            Ok(ask) => self.aside(reply, move |l| {
                l.ask_helper(&ask).map(|id| json!({ "task": id }))
            }),
            Err(e) => reply.send(Err(e)),
        }
    }

    /// `helper.wait {pane, task, timeout}`: how that one stands, once it is over
    /// or the time is.
    fn helper_waited(&mut self, req: &Request, reply: Reply) {
        #[derive(Deserialize)]
        struct P {
            pane: u64,
            task: String,
            #[serde(default)]
            timeout: f64,
        }
        /// As long as a client that fetches the result later may wait.
        const MOST: f64 = 3600.0;
        match req.params_as::<P>() {
            Ok(p) => {
                let limit = Duration::try_from_secs_f64(p.timeout.clamp(0.0, MOST));
                let limit = limit.unwrap_or_default();
                self.aside(reply, move |l| {
                    l.wait_for_helper(PaneId(p.pane), &p.task, limit)
                });
            }
            Err(e) => reply.send(Err(e)),
        }
    }

    /// Answers with what the launcher says, which can take long.
    fn aside(
        &self,
        reply: Reply,
        work: impl FnOnce(&dyn termos_core::app::Launcher) -> Result<Value, String> + Send + 'static,
    ) {
        /// So many at once; a client that went away is still one for a while.
        const MOST: usize = 32;
        static AT_IT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        use std::sync::atomic::Ordering::Relaxed;
        let Some(launcher) = self.opts.launcher.clone() else {
            return reply.send(Err(RpcError::not_found("nobody here can do that")));
        };
        if AT_IT.fetch_add(1, Relaxed) >= MOST {
            AT_IT.fetch_sub(1, Relaxed);
            return reply.send(Err(RpcError::forbidden("too many wait already")));
        }
        std::thread::spawn(move || {
            let said = work(launcher.as_ref());
            AT_IT.fetch_sub(1, Relaxed);
            reply.send(said.map_err(RpcError::invalid_params));
        });
    }

    /// `agent.reach {gate, who, host, port, leads_to?}`: a program in the
    /// sandbox wants to reach an address that nobody allowed (D-171). The
    /// process outside that stands in its way hears what the user says, however
    /// long that takes. From inside nobody can ask this ([`gate::admit`]).
    fn asks_to_reach(&mut self, req: &Request, reply: Reply) {
        let asked = req.params_as::<Reach>().and_then(|ask| {
            if !self.waits.has_room() || reply.is_for_nobody() {
                return Ok(None);
            }
            // Whose it is the gate says: only who opened that one knows it.
            let here = std::process::id();
            let paths = &self.opts.paths;
            let mut found = None;
            for e in self.sessions.values_mut() {
                let gate = e
                    .desktop
                    .gates()
                    .find(|n| paths.gate_path(here, *n) == ask.gate);
                if let Some(gate) = gate {
                    found = e.desktop.asks_to_reach(gate, &ask);
                    break;
                }
            }
            let no = || RpcError::invalid_params("no such address, or no such program");
            found.ok_or_else(no).map(Some)
        });
        match asked {
            Ok(Some(id)) => self.waits.add(On::Answer(id), None, reply),
            Ok(None) => reply.send(Ok(json!({ "state": "not-held" }))),
            Err(e) => reply.send(Err(e)),
        }
    }

    /// The user's answer goes to the hook that asked for exactly this one.
    fn give(&mut self, id: QuestionId, answer: Answer) {
        let word = match answer {
            Answer::Allow => "allow",
            Answer::Always => "always",
            Answer::Deny => "deny",
        };
        self.waits.answer(|w| {
            (w.on.question() == Some(id)).then(|| {
                let mut said = w.ended("answered");
                said["answer"] = Value::from(word);
                Ok(said)
            })
        });
    }

    fn answer_in_background(&mut self, id: QuestionId, answer: Answer) {
        let launcher = self.opts.launcher.as_deref();
        match self.background.answered(id, answer, launcher) {
            Ok(()) => self.give(id, answer),
            Err(why) => self.post_everywhere(Level::Warn, &why),
        }
    }

    /// Gives the user's answers, and keeps each hook waiting for exactly as
    /// long as its question is open here.
    fn settle_asks(&mut self) {
        let desktops = self.sessions.values_mut();
        let done: Vec<_> = desktops.flat_map(|e| e.desktop.take_answers()).collect();
        for done in done {
            match done {
                Ok((id, answer)) => self.give(id, answer),
                Err(why) => self.post_everywhere(Level::Warn, &why),
            }
        }
        if !self.config.agents.answer_from_center {
            self.background.over(|_| true);
        }
        for e in self.sessions.values_mut() {
            e.desktop.settle_held();
        }
        let desktops = self.sessions.values().flat_map(|e| e.desktop.held());
        let open: BTreeSet<QuestionId> = desktops.chain(self.background.held()).collect();
        let waiting = self.waits.questions();
        if open == waiting {
            return;
        }
        self.waits.answer(|w| {
            let over = w.on.question().is_some_and(|id| !open.contains(&id));
            over.then(|| Ok(w.ended("let-go")))
        });
        for e in self.sessions.values_mut() {
            e.desktop.held_no_more(|id| !waiting.contains(&id));
        }
        self.background.over(|r| {
            let id = r.question.as_ref().map(Question::id);
            id.is_none_or(|id| !waiting.contains(&id))
        });
    }

    // ----- control API --------------------------------------------------

    /// What an agent's hook has to know: when this server was started, and
    /// the panes with an agent in them, each with the time since when it is
    /// that one (Unix milliseconds); whether the files of turns are kept, and
    /// for how long.
    fn agents_running(&self) -> Value {
        let panes: Vec<Value> = self
            .sessions
            .values()
            .flat_map(|e| e.desktop.agents_running())
            .map(|(id, since)| json!({ "pane": id.0, "since": since }))
            .collect();
        let started = self
            .started
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        let agents = &self.config.agents;
        json!({
            "started": u64::try_from(started).unwrap_or(u64::MAX),
            "panes": panes,
            "undo": agents.undo && agents.undo_days > 0,
            "undo_days": agents.undo_days,
        })
    }

    /// What a request waits for, and how long at most, when it is one that
    /// is answered later; the error when it cannot wait for that.
    fn wait_for(&self, req: &Request) -> Option<Result<(On, Option<Duration>), RpcError>> {
        match req.method.as_str() {
            "pane.wait" => Some(self.pane_wait(req)),
            _ => None,
        }
    }

    fn control(&mut self, req: &Request) -> Result<Value, RpcError> {
        let target = || req.params_as::<TargetParams>().ok().and_then(|t| t.session);
        match req.method.as_str() {
            "server.info" => Ok(json!({
                "pid": std::process::id(),
                "version": env!("CARGO_PKG_VERSION"),
                "protocol": PROTOCOL_VERSION,
                "rpc": termos_core::wire::RPC_VERSION,
                "name": self.opts.name,
                "socket": self.opts.socket_path.display().to_string(),
                "sessions": self.sessions.len(),
                "clients": self.clients.len(),
                "started": unix_secs(self.started),
                "restorable": self.saved.iter().map(|s| s.name.clone()).collect::<Vec<_>>(),
            })),
            "plugin.list" => Ok(Value::Array(
                self.plugins
                    .plugins
                    .iter()
                    .map(|(name, st)| {
                        json!({
                            "name": name,
                            "version": st.manifest.version,
                            "description": st.manifest.description,
                            "running": st.running(),
                            "connected": st.conn.is_some(),
                            // `null` until TermOS knows.
                            "sandbox": if st.sandboxed {
                                st.holds.as_ref().or(self.plugins.holds.as_ref()).map(Holds::word)
                            } else {
                                Some("none")
                            },
                            "windows": st.windows.keys().map(|w| w.0).collect::<Vec<_>>(),
                            "commands": st.commands.keys().map(|c| format!("{name}.{c}")).collect::<Vec<_>>(),
                            "status": st.status.as_ref().map(|c| c.iter().map(|(t, _)| t.as_str()).collect::<String>()),
                        })
                    })
                    .collect(),
            )),
            "session.saved" => Ok(Value::Array(
                self.saved
                    .iter()
                    .map(|s| {
                        json!({
                            "name": s.name,
                            "saved_at": s.saved_at,
                            "workspaces": s.layout.workspaces.len(),
                            "panes": s.panes.len(),
                        })
                    })
                    .collect(),
            )),
            "session.restore" => {
                #[derive(Deserialize)]
                struct P {
                    #[serde(default)]
                    names: Option<Vec<String>>,
                }
                let p: P = req.params_as()?;
                if self.saved.is_empty() {
                    return Err(RpcError::not_found(
                        "there are no saved sessions to restore",
                    ));
                }
                if self.ask != Ask::No {
                    self.ask = Ask::No;
                }
                let (restored, failed) = self.restore_saved(None, p.names.as_deref());
                if restored.is_empty() && failed.is_empty() {
                    return Err(RpcError::not_found("no saved session has that name"));
                }
                Ok(json!({ "restored": restored, "failed": failed }))
            }
            "server.kill" => {
                self.shutdown = Some("killed by request".into());
                Ok(json!({ "stopping": true }))
            }
            "config.reload" => {
                self.reload_config();
                Ok(json!({ "reloaded": true }))
            }
            "session.list" => Ok(Value::Array(
                self.sessions
                    .iter()
                    .map(|(k, e)| {
                        let s = e.desktop.session();
                        json!({
                            "id": format!("${k}"),
                            "name": e.desktop.name(),
                            "workspaces": s.workspaces.len(),
                            "active_workspace": s.active_index(),
                            "panes": s.all_panes().len(),
                            "clients": self.clients_of(*k).len(),
                            "created": unix_secs(e.created),
                        })
                    })
                    .collect(),
            )),
            "session.new" => {
                #[derive(Deserialize)]
                struct P {
                    #[serde(default)]
                    name: Option<String>,
                    #[serde(default)]
                    cwd: Option<String>,
                }
                let p: P = req.params_as()?;
                let key = self.create_session(p.name.as_deref(), p.cwd.as_deref())?;
                Ok(json!({ "id": format!("${key}"), "name": self.session_name(key) }))
            }
            "session.kill" => {
                let key = self.target(target().as_deref())?;
                let name = self.session_name(key);
                if let Some(e) = self.sessions.get_mut(&key) {
                    e.desktop.keep_all_unsent();
                    e.desktop.end("killed");
                }
                Ok(json!({ "killed": name }))
            }
            "session.rename" => {
                #[derive(Deserialize)]
                struct P {
                    #[serde(default)]
                    session: Option<String>,
                    name: String,
                }
                let p: P = req.params_as()?;
                valid_session_name(&p.name)?;
                let key = self.target(p.session.as_deref())?;
                if self.find_session(&p.name).is_some_and(|o| o != key) {
                    return Err(RpcError::invalid_params(format!(
                        "a session named `{}` already exists",
                        p.name
                    )));
                }
                if let Some(e) = self.sessions.get_mut(&key) {
                    e.desktop.rename(p.name.clone());
                }
                Ok(json!({ "name": p.name }))
            }
            "client.list" => Ok(Value::Array(
                self.clients
                    .iter()
                    .map(|(id, c)| {
                        json!({
                            "id": id.0,
                            "session": self.session_name(c.session),
                            "cols": c.cols,
                            "rows": c.rows,
                            "watches": c.watches,
                        })
                    })
                    .collect(),
            )),
            "client.detach" => {
                // Without a session: every client (`termos detach` outside
                // TermOS); inside a pane the CLI passes its own session.
                let targets: Vec<ClientId> = match target() {
                    Some(name) => {
                        let key = self.target(Some(&name))?;
                        self.clients_of(key)
                    }
                    None => self.clients.keys().copied().collect(),
                };
                for c in &targets {
                    let session = self
                        .clients
                        .get(c)
                        .map(|conn| self.session_name(conn.session))
                        .unwrap_or_default();
                    self.send(*c, ServerMsg::Detached { session });
                }
                Ok(json!({ "detached": targets.len() }))
            }
            "pane.list" => {
                let keys: Vec<SessionKey> = match target() {
                    Some(n) => vec![self.target(Some(&n))?],
                    None => self.sessions.keys().copied().collect(),
                };
                let mut out = Vec::new();
                for k in keys {
                    let Some(e) = self.sessions.get(&k) else {
                        continue;
                    };
                    for p in e.desktop.pane_infos() {
                        let mut v = serde_json::to_value(&p)
                            .map_err(|err| RpcError::new(codes::INTERNAL_ERROR, err.to_string()))?;
                        if let Value::Object(m) = &mut v {
                            m.insert("session".into(), Value::from(e.desktop.name()));
                        }
                        out.push(v);
                    }
                }
                Ok(Value::Array(out))
            }
            // Every agent, for scripts: what each does and where, not what it
            // asks. There is no method to answer one.
            "agents.list" => {
                let session = target()
                    .map(|n| self.target(Some(&n)))
                    .transpose()?
                    .map(|k| self.session_name(k));
                let now = Instant::now();
                let rows = self.opts.agents.rows();
                let here = |r: &&Row| {
                    let of = r.place.as_ref().map(|p| &p.session);
                    session.is_none() || of == session.as_ref()
                };
                Ok(rows.iter().filter(here).map(|r| r.for_socket(now)).collect())
            }
            "pane.send-text" | "pane.send-keys" | "pane.kill" => self.pane_method(req),
            // Where it can be, `control_loop` has taken it.
            "gate.open" => Err(RpcError::new(
                codes::INVALID_REQUEST,
                "a gate is there as long as the connection that opened it: this has none",
            )),
            "notify.send" => {
                #[derive(Deserialize)]
                struct P {
                    text: String,
                    #[serde(default)]
                    level: Option<String>,
                    #[serde(default)]
                    session: Option<String>,
                    /// Also as a notification of the system.
                    #[serde(default)]
                    outside: bool,
                }
                let p: P = req.params_as()?;
                let level = match p.level.as_deref() {
                    None | Some("info") => Level::Info,
                    Some("warn" | "warning") => Level::Warn,
                    Some("error") => Level::Error,
                    Some(other) => {
                        return Err(RpcError::invalid_params(format!(
                            "unknown level `{other}` (info, warn, error)"
                        )));
                    }
                };
                let keys: Vec<SessionKey> = match p.session {
                    Some(s) => vec![self.target(Some(&s))?],
                    None => self.sessions.keys().copied().collect(),
                };
                if keys.is_empty() {
                    // For the first one that opens.
                    self.notices.push((level, p.text.clone()));
                }
                for k in &keys {
                    if let Some(e) = self.sessions.get_mut(k) {
                        if p.outside {
                            e.desktop.post_outside(level, &p.text);
                        } else {
                            e.desktop.post(level, p.text.clone());
                        }
                    }
                }
                Ok(json!({ "sessions": keys.len() }))
            }
            // A pane's text, for TermOS's MCP server (D-094).
            "pane.read" => {
                #[derive(Deserialize)]
                struct P {
                    pane: u64,
                    #[serde(default)]
                    lines: Option<usize>,
                    #[serde(default)]
                    session: Option<String>,
                    /// The last command only: its line, output and status
                    /// (OSC 133, D-116).
                    #[serde(default)]
                    command: bool,
                    /// Only commands that finished (a pane reading its own).
                    #[serde(default)]
                    finished: bool,
                }
                let p: P = req.params_as()?;
                let key = self.session_with(p.session.as_deref(), Some(p.pane))?;
                let e = self
                    .sessions
                    .get_mut(&key)
                    .ok_or_else(|| RpcError::not_found("no such session"))?;
                e.desktop.was_read(PaneId(p.pane));
                let lines = p.lines.unwrap_or(200).clamp(1, 10_000);
                let last = e
                    .desktop
                    .last_command(Some(PaneId(p.pane)), p.finished)
                    .map_err(RpcError::not_found)?
                    .map(|b| {
                        let skip = b.output.len().saturating_sub(lines);
                        json!({
                            "command": b.command,
                            "output": b.output[skip..],
                            "exit": b.exit,
                            "state": match b.state {
                                termos_term::blocks::BlockState::Prompt => "prompt",
                                termos_term::blocks::BlockState::Running => "running",
                                termos_term::blocks::BlockState::Finished => "finished",
                            },
                        })
                    });
                if p.command {
                    return Ok(json!({ "pane": p.pane, "last_command": last }));
                }
                let text = e
                    .desktop
                    .read_pane(Some(PaneId(p.pane)), lines)
                    .map_err(RpcError::not_found)?;
                Ok(json!({ "pane": p.pane, "lines": text, "last_command": last }))
            }
            // An agent CLI's hook (`termos agent event`, D-116): it needs
            // the user, finished a turn, or started a conversation.
            "agent.event" => {
                #[derive(Deserialize)]
                struct P {
                    #[serde(flatten)]
                    event: crate::attention::AgentEvent,
                    #[serde(default)]
                    session: Option<String>,
                }
                // A session in the background marks no pane; what it asked
                // before is over.
                #[derive(Deserialize)]
                struct Nowhere {
                    pane: Option<u64>,
                    kind: EventKind,
                    #[serde(default)]
                    conversation: Option<String>,
                    #[serde(default)]
                    of_subagent: bool,
                }
                let n: Nowhere = req.params_as()?;
                if n.pane.is_none() {
                    if !n.of_subagent && n.kind != EventKind::NeedsYou {
                        self.background.over(|r| r.conversation == n.conversation);
                    }
                    return Ok(self.agents_running());
                }
                let p: P = req.params_as()?;
                let key = self.session_with(p.session.as_deref(), Some(p.event.pane))?;
                let e = self
                    .sessions
                    .get_mut(&key)
                    .ok_or_else(|| RpcError::not_found("no such session"))?;
                e.desktop
                    .agent_event(p.event)
                    .map_err(RpcError::not_found)?;
                // Whether the hook keeps the files of the turn, and which
                // turns are over without a word (D-141).
                Ok(self.agents_running())
            }
            // The same without an event: for the turns that nobody ended, and
            // for sessions that are in no pane.
            "agent.running" => Ok(self.agents_running()),
            // The files at a turn's begin or end were not kept: the hook has
            // no log of its own.
            "agent.not-kept" => {
                #[derive(Deserialize)]
                struct P {
                    cli: String,
                    #[serde(default)]
                    pane: Option<u64>,
                    why: String,
                }
                let p: P = req.params_as()?;
                let short = |s: &str| s.chars().take(500).collect::<String>();
                tracing::warn!(
                    "{:?} in pane {:?}: a turn's files were not kept: {:?}",
                    short(&p.cli),
                    p.pane,
                    short(&p.why)
                );
                Ok(json!({}))
            }
            // The command center's Go (D-093): show a pane, switching to
            // its workspace.
            "pane.focus" => {
                #[derive(Deserialize)]
                struct P {
                    pane: u64,
                    #[serde(default)]
                    session: Option<String>,
                }
                let p: P = req.params_as()?;
                let key = self.session_with(p.session.as_deref(), Some(p.pane))?;
                let e = self
                    .sessions
                    .get_mut(&key)
                    .ok_or_else(|| RpcError::not_found("no such session"))?;
                e.desktop
                    .bring_to_front(PaneId(p.pane))
                    .map_err(RpcError::not_found)?;
                Ok(json!({ "session": e.desktop.name() }))
            }
            // `tos` (D-085): acting on the pane it runs in.
            "pane.command" => {
                #[derive(Deserialize)]
                struct P {
                    command: String,
                    #[serde(default)]
                    session: Option<String>,
                    #[serde(default)]
                    pane: Option<u64>,
                }
                let p: P = req.params_as()?;
                let cmd: Command = p
                    .command
                    .parse()
                    .map_err(|e: CommandError| RpcError::invalid_params(e.0))?;
                let key = self.session_with(p.session.as_deref(), p.pane)?;
                let client = self.newest_client(key);
                let text = cmd.to_string();
                let e = self
                    .sessions
                    .get_mut(&key)
                    .ok_or_else(|| RpcError::not_found("no such session"))?;
                e.desktop
                    .focus_pane(p.pane.map(PaneId))
                    .map_err(RpcError::not_found)?;
                e.desktop
                    .for_control(|d| d.run_as(client, cmd))
                    .map_err(RpcError::forbidden)?;
                Ok(json!({ "ran": text }))
            }
            "pane.open" => {
                #[derive(Deserialize)]
                struct P {
                    argv: Vec<String>,
                    #[serde(default, rename = "where")]
                    place: Option<String>,
                    #[serde(default)]
                    cwd: Option<PathBuf>,
                    #[serde(default)]
                    session: Option<String>,
                    /// The pane it is opened from, and beside.
                    #[serde(default)]
                    pane: Option<u64>,
                    #[serde(default)]
                    env: BTreeMap<String, String>,
                    /// The pane stays when the program has ended.
                    #[serde(default)]
                    keep: bool,
                    /// `false`: the user stays where they are.
                    #[serde(default)]
                    focus: Option<bool>,
                    /// Keep all it prints as the output of a run, of this
                    /// command line.
                    #[serde(default)]
                    log: Option<String>,
                }
                let p: P = req.params_as()?;
                let key = self.session_with(p.session.as_deref(), p.pane)?;
                let e = self
                    .sessions
                    .get_mut(&key)
                    .ok_or_else(|| RpcError::not_found("no such session"))?;
                let opened = e
                    .desktop
                    .open_program(Opening {
                        argv: p.argv,
                        place: p.place.unwrap_or_else(|| "auto".into()),
                        cwd: p.cwd,
                        from: p.pane.map(PaneId),
                        env: p.env.into_iter().collect(),
                        keep: p.keep,
                        quiet: p.focus == Some(false),
                        log: p.log,
                    })
                    .map_err(RpcError::invalid_params)?;
                let mut said = json!({ "pane": opened.pane.0 });
                if let Some(run) = opened.run {
                    said["run"] = Value::from(run);
                }
                Ok(said)
            }
            "pane.rename" => {
                #[derive(Deserialize)]
                struct P {
                    pane: u64,
                    #[serde(default)]
                    name: String,
                    #[serde(default)]
                    session: Option<String>,
                }
                let p: P = req.params_as()?;
                let key = self.session_with(p.session.as_deref(), Some(p.pane))?;
                let e = self
                    .sessions
                    .get_mut(&key)
                    .ok_or_else(|| RpcError::not_found("no such session"))?;
                e.desktop
                    .rename_pane(PaneId(p.pane), &p.name)
                    .map_err(RpcError::not_found)?;
                Ok(json!({ "pane": p.pane }))
            }
            "clipboard.copy" => {
                #[derive(Deserialize)]
                struct P {
                    text: String,
                    #[serde(default)]
                    session: Option<String>,
                }
                let p: P = req.params_as()?;
                let key = self.target(p.session.as_deref())?;
                let bytes = p.text.len();
                if let Some(e) = self.sessions.get_mut(&key) {
                    e.desktop.copy_from_command(p.text);
                }
                Ok(json!({ "bytes": bytes }))
            }
            "clipboard.get" => {
                let newest = self
                    .clipboard
                    .lock()
                    .ok()
                    .and_then(|h| h.entries().next().map(|e| e.text.clone()));
                Ok(match newest {
                    Some(text) => json!({ "text": text }),
                    None => json!({}),
                })
            }
            "command.run" => {
                #[derive(Deserialize)]
                struct P {
                    command: String,
                    #[serde(default)]
                    session: Option<String>,
                }
                let p: P = req.params_as()?;
                let cmd: Command = p
                    .command
                    .parse()
                    .map_err(|e: CommandError| RpcError::invalid_params(e.0))?;
                self.run_command(p.session.as_deref(), cmd)
            }
            other => {
                // Every named desktop command is a method too:
                // `termos msg pane.split-right`.
                #[derive(Deserialize, Default)]
                struct P {
                    #[serde(default)]
                    arg: Option<String>,
                }
                let text = match req.params_as::<P>().unwrap_or_default().arg {
                    Some(a) => format!("{other} {a}"),
                    None => other.to_owned(),
                };
                if self.plugins.commands().iter().any(|c| c.name == other) {
                    let key = self.target(target().as_deref())?;
                    let session = Some(self.session_name(key));
                    self.invoke_plugin_command(other, session);
                    return Ok(json!({ "invoked": other }));
                }
                match text.parse::<Command>() {
                    Ok(cmd) => self.run_command(target().as_deref(), cmd),
                    Err(_) => Err(RpcError::new(
                        codes::METHOD_NOT_FOUND,
                        format!("unknown method `{other}`"),
                    )),
                }
            }
        }
    }

    fn pane_method(&mut self, req: &Request) -> Result<Value, RpcError> {
        #[derive(Deserialize)]
        struct P {
            #[serde(default)]
            session: Option<String>,
            #[serde(default)]
            pane: Option<u64>,
            #[serde(default)]
            text: Option<String>,
            #[serde(default)]
            keys: Vec<String>,
            /// `text` is a saved command: typed as text, whatever is in it,
            /// and run with `enter` only.
            #[serde(default)]
            paste: bool,
            #[serde(default)]
            enter: bool,
        }
        let p: P = req.params_as()?;
        let key = match (p.session.as_deref(), p.pane) {
            (Some(s), _) => self.target(Some(s))?,
            (None, Some(id)) => self
                .sessions
                .iter()
                .find(|(_, e)| e.desktop.has_pane(PaneId(id)))
                .map(|(k, _)| *k)
                .ok_or_else(|| RpcError::not_found(format!("no pane {}", PaneId(id))))?,
            (None, None) => self.target(None)?,
        };
        let e = self
            .sessions
            .get_mut(&key)
            .ok_or_else(|| RpcError::not_found("no such session"))?;
        let pane = p.pane.map(PaneId);
        let to = pane.or_else(|| e.desktop.focused());
        let ended = to.and_then(|id| e.desktop.pane(id)?.ended());
        if ended.is_some() && req.method != "pane.kill" {
            return Err(RpcError::invalid_params(
                "the program in that pane has ended: nobody would read this",
            ));
        }
        // For who waits for the command that this is, or goes to.
        let block = e.desktop.typed_into(pane);
        match req.method.as_str() {
            "pane.kill" => {
                let id = pane.ok_or_else(|| RpcError::invalid_params("`pane` is required"))?;
                if !e.desktop.kill_pane(id) {
                    return Err(RpcError::not_found(format!("no pane {id}")));
                }
            }
            "pane.send-keys" => {
                let keys = p
                    .keys
                    .iter()
                    .map(|k| k.parse::<KeyEvent>())
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|err| RpcError::invalid_params(err.to_string()))?;
                e.desktop
                    .for_control(|d| d.send_keys(pane, &keys))
                    .map_err(RpcError::forbidden)?
                    .map_err(RpcError::not_found)?;
            }
            _ => {
                let text = p
                    .text
                    .ok_or_else(|| RpcError::invalid_params("`text` is required"))?;
                e.desktop
                    .for_control(|d| {
                        if p.paste {
                            d.paste_text(pane, &text, p.enter)
                        } else {
                            d.send_text(pane, &text)
                        }
                    })
                    .map_err(RpcError::forbidden)?
                    .map_err(RpcError::not_found)?;
            }
        }
        let mut done = json!({ "ok": true });
        if let Some(block) = block.filter(|_| req.method != "pane.kill") {
            done["block"] = Value::from(block);
        }
        Ok(done)
    }

    /// The session named, else the one holding `pane`, else the default.
    fn session_with(
        &self,
        session: Option<&str>,
        pane: Option<u64>,
    ) -> Result<SessionKey, RpcError> {
        match (session, pane) {
            (Some(s), _) => self.target(Some(s)),
            (None, Some(id)) => self
                .sessions
                .iter()
                .find(|(_, e)| e.desktop.has_pane(PaneId(id)))
                .map(|(k, _)| *k)
                .ok_or_else(|| RpcError::not_found(format!("no pane {}", PaneId(id)))),
            (None, None) => self.target(None),
        }
    }

    fn run_command(&mut self, session: Option<&str>, cmd: Command) -> Result<Value, RpcError> {
        let key = self.target(session)?;
        // Act as the session's newest client when there is one, so session
        // commands (switch, new, detach) have someone to act on.
        let client = self.newest_client(key);
        let text = cmd.to_string();
        if let Some(e) = self.sessions.get_mut(&key) {
            e.desktop
                .for_control(|d| d.run_as(client, cmd))
                .map_err(RpcError::forbidden)?;
        }
        Ok(json!({ "ran": text }))
    }
}

/// The signals that stop the server (it saves snapshots first).
#[cfg(unix)]
struct Signals {
    term: tokio::signal::unix::Signal,
    int: tokio::signal::unix::Signal,
    hup: tokio::signal::unix::Signal,
}

#[cfg(unix)]
impl Signals {
    fn new() -> Option<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        Some(Self {
            term: signal(SignalKind::terminate()).ok()?,
            int: signal(SignalKind::interrupt()).ok()?,
            hup: signal(SignalKind::hangup()).ok()?,
        })
    }

    async fn recv(&mut self) -> &'static str {
        tokio::select! {
            _ = self.term.recv() => "SIGTERM",
            _ = self.int.recv() => "SIGINT",
            _ = self.hup.recv() => "SIGHUP",
        }
    }
}

/// What stops the server on Windows: console events, and logoff and
/// shutdown heard by a hidden window (D-107), which waits until the
/// snapshots are written ([`Signals::saved`]).
#[cfg(windows)]
struct Signals {
    c: tokio::signal::windows::CtrlC,
    brk: tokio::signal::windows::CtrlBreak,
    close: tokio::signal::windows::CtrlClose,
    logoff: tokio::signal::windows::CtrlLogoff,
    shutdown: tokio::signal::windows::CtrlShutdown,
    ending: Option<tokio::sync::mpsc::UnboundedReceiver<std::sync::mpsc::SyncSender<()>>>,
    /// Sent once the sessions are saved: Windows is waiting.
    ack: Option<std::sync::mpsc::SyncSender<()>>,
}

#[cfg(windows)]
impl Signals {
    fn new() -> Option<Self> {
        use tokio::signal::windows;
        Some(Self {
            c: windows::ctrl_c().ok()?,
            brk: windows::ctrl_break().ok()?,
            close: windows::ctrl_close().ok()?,
            logoff: windows::ctrl_logoff().ok()?,
            shutdown: windows::ctrl_shutdown().ok()?,
            ending: crate::endsession::listen(),
            ack: None,
        })
    }

    async fn recv(&mut self) -> &'static str {
        let ending = async {
            match &mut self.ending {
                Some(rx) => rx.recv().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            _ = self.c.recv() => "Ctrl+C",
            _ = self.brk.recv() => "Ctrl+Break",
            _ = self.close.recv() => "the console closing",
            _ = self.logoff.recv() => "logoff",
            _ = self.shutdown.recv() => "shutdown",
            ack = ending => {
                self.ack = ack;
                "logoff or shutdown"
            }
        }
    }

    /// The sessions are saved: Windows may go on.
    fn saved(&mut self) {
        if let Some(ack) = self.ack.take() {
            let _ = ack.send(());
        }
    }
}

async fn recv_signal(signals: &mut Option<Signals>) -> &'static str {
    match signals {
        Some(s) => s.recv().await,
        None => std::future::pending().await,
    }
}

async fn sleep_until(deadline: Option<Instant>) {
    match deadline {
        Some(t) => tokio::time::sleep_until(tokio::time::Instant::from_std(t)).await,
        None => std::future::pending::<()>().await,
    }
}

async fn recv_reload(rx: &mut Option<mpsc::UnboundedReceiver<()>>) -> Option<()> {
    match rx {
        Some(r) => r.recv().await,
        None => std::future::pending().await,
    }
}

async fn write_response(write: &mut LocalWrite, resp: &Response) -> io::Result<()> {
    write.write_all(wire::to_line(resp).as_bytes()).await
}

/// One connection at the session's socket or at a gate: peer check, handshake,
/// then the frontend frame pump or the control request loop.
async fn handle_conn(stream: LocalStream, connector: Connector, allowed: PeerId) {
    let peer_ok = stream.peer().is_ok_and(|p| p == allowed);
    let (read, mut write) = stream.into_split();
    if !peer_ok {
        let e = RpcError::forbidden("connections from other users are not allowed");
        let _ = write_response(&mut write, &Response::err(Value::Null, e)).await;
        return;
    }
    let mut reader = BufReader::new(read);
    let Ok(Some(line)) = read_line(&mut reader).await else {
        return;
    };
    let req = match wire::parse_message(&line) {
        Ok(Message::Request(r)) => r,
        Ok(Message::Response(_)) => {
            let e = RpcError::new(codes::HELLO_REQUIRED, "the first message must be `hello`");
            let _ = write_response(&mut write, &Response::err(Value::Null, e)).await;
            return;
        }
        Err(e) => {
            let _ = write_response(&mut write, &Response::err(Value::Null, e)).await;
            return;
        }
    };
    let id = req.id.clone().unwrap_or(Value::Null);
    let hello = match wire::check_hello(&req) {
        Ok(h) => h,
        Err(e) => {
            let _ = write_response(&mut write, &Response::err(id, e)).await;
            return;
        }
    };
    if let Some(Err(e)) = connector
        .guest
        .as_deref()
        .map(|g| gate::welcomes(g, &hello))
    {
        let _ = write_response(&mut write, &Response::err(id, e)).await;
        return;
    }
    match hello.kind {
        ConnKind::Frontend => match connector.attach_raw(hello, false).await {
            Ok(att) => {
                let reply = serde_json::to_value(hello_reply(
                    ConnKind::Frontend,
                    Some(att.session.clone()),
                ))
                .unwrap_or(Value::Null);
                if write_response(&mut write, &Response::ok(id, reply))
                    .await
                    .is_err()
                {
                    let _ = connector
                        .events
                        .send(Event::Disconnected { client: att.client });
                    return;
                }
                frontend_pump(reader, write, att, connector).await;
            }
            Err(e) => {
                let _ = write_response(&mut write, &Response::err(id, e)).await;
            }
        },
        ConnKind::Control => {
            let reply =
                serde_json::to_value(hello_reply(ConnKind::Control, None)).unwrap_or(Value::Null);
            if write_response(&mut write, &Response::ok(id, reply))
                .await
                .is_ok()
            {
                control_loop(reader, write, connector).await;
            }
        }
        ConnKind::Plugin => {
            let token = hello.token.clone().unwrap_or_default();
            match connector.plugin_hello(token).await {
                Ok((name, conn, rx)) => {
                    let reply = serde_json::to_value(hello_reply(ConnKind::Plugin, None))
                        .unwrap_or(Value::Null);
                    if write_response(&mut write, &Response::ok(id, reply))
                        .await
                        .is_ok()
                    {
                        plugin_loop(reader, write, &name, rx, &connector).await;
                    }
                    let _ = connector
                        .events
                        .send(Event::PluginGone { plugin: name, conn });
                }
                Err(e) => {
                    let _ = write_response(&mut write, &Response::err(id, e)).await;
                }
            }
        }
    }
}

/// Frames to the frontend, input from it.
async fn frontend_pump(
    mut reader: BufReader<LocalRead>,
    mut write: LocalWrite,
    att: Attached,
    connector: Connector,
) {
    let client = att.client;
    let events = connector.events.clone();
    let reader_task = tokio::spawn(async move {
        let mut decoder = FrameDecoder::new();
        let mut buf = vec![0u8; 64 * 1024];
        'conn: loop {
            match reader.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => decoder.push(&buf[..n]),
            }
            loop {
                match decoder.next_frame::<ClientMsg>() {
                    Ok(Some(msg)) => {
                        if events.send(Event::FrontendMsg { client, msg }).is_err() {
                            break 'conn;
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        tracing::warn!("bad frame from {client}: {e}");
                        break 'conn;
                    }
                }
            }
        }
        let _ = events.send(Event::Disconnected { client });
    });
    let mut rx = att.rx;
    while let Some(msg) = rx.recv().await {
        let is_frame = matches!(msg, ServerMsg::Frame(_));
        let last = matches!(msg, ServerMsg::Detached { .. } | ServerMsg::Exit { .. });
        match wire::encode_frame(&msg) {
            Ok(bytes) => {
                if write.write_all(&bytes).await.is_err() {
                    break;
                }
            }
            Err(e) => tracing::warn!("cannot encode a message for {client}: {e}"),
        }
        if is_frame {
            let _ = connector.events.send(Event::FrameWritten { client });
        }
        if last {
            break;
        }
    }
    let _ = write.shutdown().await;
    reader_task.abort();
    let _ = connector.events.send(Event::Disconnected { client });
}

/// A plugin's requests in, its responses and the server's notifications
/// out, until either side hangs up.
async fn plugin_loop(
    mut reader: BufReader<LocalRead>,
    mut write: LocalWrite,
    name: &str,
    mut notes: mpsc::UnboundedReceiver<String>,
    connector: &Connector,
) {
    let (resp_tx, mut resp_rx) = mpsc::unbounded_channel::<String>();
    let _writer = Task(tokio::spawn(async move {
        loop {
            let line = tokio::select! {
                Some(l) = notes.recv() => l,
                Some(l) = resp_rx.recv() => l,
                else => break,
            };
            if write.write_all(line.as_bytes()).await.is_err() {
                break;
            }
        }
        let _ = write.shutdown().await;
    }));
    while let Ok(Some(line)) = read_line(&mut reader).await {
        if line.trim().is_empty() {
            continue;
        }
        let resp = match wire::parse_message(&line) {
            Ok(Message::Request(req)) => connector.plugin_request(name, req).await,
            Ok(Message::Response(_)) => None,
            Err(e) => Some(Response::err(Value::Null, e)),
        };
        if let Some(r) = resp
            && resp_tx.send(wire::to_line(&r)).is_err()
        {
            break;
        }
    }
}

/// Newline-delimited JSON-RPC requests until the peer hangs up, one after
/// the other. While the answer to one is due, the connection is read on:
/// a client that goes away waits for nothing any more.
async fn control_loop(
    mut reader: BufReader<LocalRead>,
    mut write: LocalWrite,
    connector: Connector,
) {
    /// The most requests taken in ahead of an answer.
    const AHEAD: usize = 16;
    // A task of its own: a line is not read by halves when an answer comes.
    let (tx, mut lines) = mpsc::channel(AHEAD);
    let full = Arc::new(tokio::sync::Notify::new());
    let is_full = Arc::clone(&full);
    let mut reading = Task(tokio::spawn(async move {
        while let Ok(Some(line)) = read_line(&mut reader).await {
            let sent = match tx.try_send(line) {
                Err(mpsc::error::TrySendError::Full(line)) => {
                    is_full.notify_one();
                    tx.send(line).await.is_ok()
                }
                other => other.is_ok(),
            };
            if !sent {
                return;
            }
        }
    }));
    // The gates this client has opened: they go with it.
    let mut gates = Vec::new();
    let mut left = false;
    while let Some(line) = lines.recv().await {
        if line.trim().is_empty() {
            continue;
        }
        let resp = match wire::parse_message(&line) {
            Ok(Message::Request(req)) if req.method == "gate.open" && connector.guest.is_none() => {
                let id = req.id.clone().unwrap_or(Value::Null);
                Some(match connector.open_gate(req).await {
                    Ok(gate) => {
                        let socket = gate.endpoint.display().to_string();
                        gates.push(gate);
                        Response::ok(id, json!({ "socket": socket }))
                    }
                    Err(e) => Response::err(id, e),
                })
            }
            Ok(Message::Request(req)) => {
                let caller = Caller::fresh();
                let mut answer = connector.request(caller, req);
                loop {
                    // With so much behind it nobody would notice that the
                    // client goes away: no wait then either.
                    if left || lines.len() == AHEAD {
                        // What can be answered at once was, before this: a
                        // client may close its end when it has asked.
                        let _ = connector.events.send(Event::CallerLeft(caller));
                        break answer.await.ok().flatten();
                    }
                    tokio::select! {
                        r = &mut answer => break r.ok().flatten(),
                        _ = &mut reading.0 => left = true,
                        () = full.notified() => {}
                    }
                }
            }
            Ok(Message::Response(_)) => None,
            Err(e) => Some(Response::err(Value::Null, e)),
        };
        if let Some(r) = resp
            && write_response(&mut write, &r).await.is_err()
        {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use termos_render::cell::Style;

    #[test]
    fn session_names() {
        assert!(valid_session_name("main").is_ok());
        assert!(valid_session_name("web dev").is_ok());
        for bad in ["", " ", "$1", "a/b", "a:b", "x\u{7}"] {
            assert!(valid_session_name(bad).is_err(), "{bad:?}");
        }
        assert!(valid_session_name(&"x".repeat(65)).is_err());
    }

    #[test]
    fn cropping_keeps_frames_inside_small_clients() {
        let mut g = Grid::new(10, 3);
        g.put_str(0, 0, "abcdefgh界", Style::new(), 10);
        g.put_str(0, 2, "zz", Style::new(), 10);
        let spans = crop(full(&g), 9, 2);
        assert!(spans.iter().all(|s| s.row < 2));
        let first = spans.iter().find(|s| s.row == 0).expect("row 0 is sent");
        assert_eq!(first.cells.len(), 9);
        // The wide character at columns 8-9 does not fit: it became a blank.
        assert_eq!(first.cells[8].width, 1);
    }
}
