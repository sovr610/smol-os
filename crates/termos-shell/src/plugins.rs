// SPDX-License-Identifier: GPL-3.0-or-later
//! The plugin host (DECISIONS.md D-034).
//!
//! A plugin lives in `~/.config/termos/plugins/<name>/` with a
//! `plugin.toml` manifest, and runs only while its name is listed in
//! `[plugins] enabled` (listing it is the user's consent). The server
//! launches it with `TERMOS_SOCKET`, `TERMOS_PLUGIN_NAME` and a fresh
//! `TERMOS_PLUGIN_TOKEN`; the plugin connects back, identifies itself with
//! the token, and may then do what its manifest's `[permissions]` allow.
//!
//! `TERMOS_SOCKET` is an endpoint of its own ([`crate::server`]'s gates,
//! D-166): at the session's socket it could ask for anything. Of the
//! environment it gets no keys but those its manifest names in `env`.
//!
//! On Windows each runs in a container of its own (D-170). The sandbox's
//! helper says how that went before the plugin begins ([`Said`]).
//!
//! Plugin windows are in-process [`App`]s whose content the plugin draws
//! remotely ([`PluginWindow`]); their input goes back to the plugin as
//! notifications. A plugin that exits is not restarted (v1); the user is
//! told.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use ratatui_core::buffer::Buffer;
use ratatui_core::layout::Rect as TuiRect;
use serde::Deserialize;
use termos_core::app::{App, AppEffect, tui_style};
use termos_core::container::{self, Said};
use termos_core::ids::PaneId;
use termos_core::input::{KeyEvent, MouseEvent, MouseKind};
use termos_core::secret_env::secret_env_names;
use termos_plugin::proto::env;
use termos_plugin::{Line, Span};
use termos_render::cell::{Attrs, Style};
use termos_render::color::Color;
use termos_render::theme::Theme;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _};
use tokio::sync::{mpsc, oneshot};
use unicode_width::UnicodeWidthStr;

use crate::commands::Command;
use crate::server::gate::{Gate, Gates, Guest};

/// What a plugin may do.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Permissions {
    /// Open, draw and close windows.
    pub windows: bool,
    /// Show a status-line widget.
    pub status: bool,
    /// Add palette commands.
    pub commands: bool,
    /// Post notifications.
    pub notify: bool,
    /// Reach the network from the sandbox (D-064).
    pub network: bool,
}

/// `plugin.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub name: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub description: String,
    /// The program and its arguments. A program with a `/` is relative to
    /// the plugin directory; a bare name is looked up in `PATH`.
    pub exec: Vec<String>,
    #[serde(default)]
    pub permissions: Permissions,
    /// Variables with keys that it gets all the same: others whose names look
    /// like a secret's are kept from it.
    #[serde(default)]
    pub env: Vec<String>,
}

/// The sandbox plugins run in (D-064).
#[derive(Debug, Clone)]
pub struct PluginSandbox {
    /// The `termos` binary, for `termos sandbox run`.
    pub termos: PathBuf,
    /// How well it holds here. It starts programs, so it is asked once, on a
    /// thread that may wait. `None`: the helper says it for each plugin.
    pub holds: Option<fn(&Path) -> Holds>,
    pub take_back: Option<TakeBack>,
}

/// Takes back what plugins were given that are not enabled any more: from
/// those with a folder in the first, unless the second says that they are. It
/// may take a while.
pub type TakeBack = fn(&Path, &dyn Fn(&str) -> bool) -> io::Result<usize>;

/// How well plugins are held; else why not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Holds {
    Full,
    /// They cannot write elsewhere, and that is all.
    Partly(String),
    No(String),
}

impl Holds {
    /// For `plugin.list`.
    pub(crate) fn word(&self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Partly(_) => "partly",
            Self::No(_) => "none",
        }
    }

    /// What the user is told where it is less than they were promised.
    pub(crate) fn notice(&self, plugins: &[&str]) -> Option<String> {
        let who = plugins.join(", ");
        match self {
            Self::Full => None,
            Self::Partly(why) => Some(format!(
                "Plugins are not wholly in the sandbox ({why}): {who} can read your files and control TermOS."
            )),
            Self::No(why) => Some(format!(
                "Plugins run without the sandbox ({why}): {who} can do all that you can."
            )),
        }
    }
}

/// Plugin names: lowercase letters, digits, `-` and `_`, at most 32.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

/// Reads and checks `<dir>/plugin.toml`; its name must be the directory's.
pub fn load_manifest(dir: &Path) -> Result<Manifest, String> {
    let path = dir.join("plugin.toml");
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let m: Manifest =
        toml::from_str(&text).map_err(|e| format!("{}: {}", path.display(), e.message()))?;
    let dir_name = dir.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    if m.name != dir_name {
        return Err(format!(
            "{}: name = \"{}\" must match the directory name \"{dir_name}\"",
            path.display(),
            m.name
        ));
    }
    if !valid_name(&m.name) {
        return Err(format!(
            "{}: invalid plugin name \"{}\" (lowercase letters, digits, - and _)",
            path.display(),
            m.name
        ));
    }
    if m.exec.first().is_none_or(String::is_empty) {
        return Err(format!("{}: exec must name a program", path.display()));
    }
    if let Some(bad) = m.env.iter().find(|n| !valid_variable(n)) {
        return Err(format!(
            "{}: env cannot name \"{bad}\" (letters, digits and _; not TermOS's own)",
            path.display()
        ));
    }
    Ok(m)
}

fn valid_variable(name: &str) -> bool {
    let known = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    !name.is_empty() && name.bytes().all(known) && !name.to_ascii_uppercase().starts_with("TERMOS")
}

/// The variables of `set` that a plugin does not get. `named`: those its
/// manifest asks for, whatever their case, as on Windows.
fn kept_from(set: impl Iterator<Item = String>, named: &[String]) -> Vec<String> {
    let mut out = secret_env_names(set.map(|k| (k, String::new())));
    out.retain(|k| !named.iter().any(|n| n.eq_ignore_ascii_case(k)));
    out
}

/// The longest line of a plugin's stderr; a longer one is more than one.
const LONGEST: u64 = 8 * 1024;

/// Writes what a plugin says on stderr into the log; gives the last line.
/// `helper` hears what the sandbox's helper says before the plugin begins.
async fn log_stderr(
    from: Option<tokio::process::ChildStderr>,
    plugin: String,
    mut helper: Option<impl Fn(Said)>,
) -> String {
    let mut last = String::new();
    let Some(from) = from else {
        return last;
    };
    let (mut from, mut read) = (tokio::io::BufReader::new(from), Vec::new());
    loop {
        read.clear();
        let mut some = (&mut from).take(LONGEST);
        // Not all write UTF-8: Python on Windows does not.
        if !matches!(some.read_until(b'\n', &mut read).await, Ok(1..)) {
            return last;
        }
        let line = String::from_utf8_lossy(&read);
        let line = line.trim_end_matches(['\r', '\n']).to_owned();
        if let Some(said) = helper.as_ref().and(Said::parse(&line)) {
            let begins = !matches!(said, Said::Opens(_));
            helper.iter().for_each(|h| h(said.clone()));
            if begins {
                // From here on it is the plugin that speaks.
                helper = None;
            }
        }
        tracing::info!(plugin = %plugin, "{line}");
        last = line;
    }
}

/// The last line of a plugin that has ended, if what it leaves behind does not
/// keep its stderr open.
async fn last_line(log: tokio::task::JoinHandle<String>) -> Option<String> {
    const SOON: std::time::Duration = std::time::Duration::from_secs(1);
    tokio::time::timeout(SOON, log).await.ok()?.ok()
}

/// A plugin's process. On Windows with all that it starts, as `termos sandbox
/// run` is not the plugin itself there.
struct Running {
    child: tokio::process::Child,
    #[cfg(windows)]
    job: Option<termos_core::job::Job>,
}

impl Running {
    #[cfg(not(windows))]
    fn start(cmd: &mut tokio::process::Command) -> io::Result<Self> {
        Ok(Self {
            child: cmd.spawn()?,
        })
    }

    #[cfg(windows)]
    fn start(cmd: &mut tokio::process::Command) -> io::Result<Self> {
        // With a console of its own, which nobody sees: in the server's it
        // could send Ctrl+Break to the server, from its sandbox too.
        let child = cmd
            .creation_flags(termos_core::job::CREATE_SUSPENDED | termos_core::job::CREATE_NO_WINDOW)
            .spawn()?;
        // Dropped on an error, the child is killed.
        let (process, pid) = child
            .raw_handle()
            .zip(child.id())
            .ok_or_else(|| io::Error::other("it exited before it started"))?;
        let job = termos_core::job::Job::start(process, pid)?;
        if let Some(Err(e)) = job.as_ref().map(termos_core::job::Job::ends_with_us) {
            tracing::warn!("a plugin can outlive this server: {e}");
        }
        Ok(Self { child, job })
    }

    async fn stop(&mut self) {
        #[cfg(windows)]
        if let Some(job) = &self.job {
            job.terminate();
        }
        let _ = self.child.kill().await;
    }
}

/// The per-launch token a plugin proves its identity with. Never printed.
#[derive(Clone, PartialEq, Eq)]
pub struct Token(String);

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Token(<redacted>)")
    }
}

impl Token {
    /// 128 random bits from the operating system, as hex.
    pub fn generate() -> io::Result<Self> {
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes).map_err(|e| io::Error::other(e.to_string()))?;
        Ok(Self(bytes.iter().map(|b| format!("{b:02x}")).collect()))
    }

    /// Compares without stopping at the first difference.
    pub fn matches(&self, other: &str) -> bool {
        let (a, b) = (self.0.as_bytes(), other.as_bytes());
        a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
    }

    pub(crate) fn expose(&self) -> &str {
        &self.0
    }
}

/// Styled text as the desktop draws it.
pub type Cells = Vec<(String, Style)>;

fn parse_color(c: Option<&String>) -> Color {
    c.and_then(|c| c.parse().ok()).unwrap_or(Color::Default)
}

/// Converts protocol spans to styled runs (unknown colours become the
/// default colour; control characters are dropped).
pub fn to_cells(line: &Line) -> Cells {
    line.spans()
        .iter()
        .map(|s: &Span| {
            let mut attrs = Attrs::empty();
            for (on, a) in [
                (s.bold, Attrs::BOLD),
                (s.dim, Attrs::DIM),
                (s.italic, Attrs::ITALIC),
                (s.underline, Attrs::UNDERLINE),
                (s.reverse, Attrs::REVERSE),
            ] {
                if on {
                    attrs |= a;
                }
            }
            let style = Style::new()
                .fg(parse_color(s.fg.as_ref()))
                .bg(parse_color(s.bg.as_ref()))
                .attrs(attrs);
            (s.text.chars().filter(|c| !c.is_control()).collect(), style)
        })
        .collect()
}

/// Cuts styled runs to `max` columns.
pub fn truncate_cells(cells: Cells, max: usize) -> Cells {
    let mut used = 0;
    let mut out = Vec::new();
    for (text, style) in cells {
        let mut kept = String::new();
        for ch in text.chars() {
            let w = UnicodeWidthStr::width(ch.encode_utf8(&mut [0; 4]) as &str);
            if used + w > max {
                break;
            }
            used += w;
            kept.push(ch);
        }
        let full = kept.len() == text.len();
        if !kept.is_empty() {
            out.push((kept, style));
        }
        if !full {
            break;
        }
    }
    out
}

/// What plugin windows report to the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HostEvent {
    Key {
        plugin: String,
        window: PaneId,
        key: KeyEvent,
    },
    Mouse {
        plugin: String,
        window: PaneId,
        kind: &'static str,
        x: u16,
        y: u16,
    },
    Resize {
        plugin: String,
        window: PaneId,
        cols: u16,
        rows: u16,
    },
    Closed {
        plugin: String,
        window: PaneId,
    },
    /// A plugin process ended.
    Exited {
        plugin: String,
        generation: u64,
        status: String,
    },
    /// How well the sandbox holds that they were started in.
    Holds(Holds),
    /// What the helper says of one of them.
    Helper {
        plugin: String,
        generation: u64,
        said: Said,
    },
}

/// What a plugin window shows (shared between the window and the host).
#[derive(Debug, Default)]
pub(crate) struct PluginView {
    pub(crate) title: String,
    pub(crate) lines: Vec<Cells>,
}

pub(crate) type SharedView = Arc<Mutex<PluginView>>;

/// A window drawn by a plugin.
pub(crate) struct PluginWindow {
    plugin: String,
    id: PaneId,
    view: SharedView,
    events: mpsc::UnboundedSender<HostEvent>,
    size: Option<(u16, u16)>,
}

impl PluginWindow {
    pub(crate) fn new(
        plugin: &str,
        id: PaneId,
        view: SharedView,
        events: mpsc::UnboundedSender<HostEvent>,
    ) -> Self {
        Self {
            plugin: plugin.to_owned(),
            id,
            view,
            events,
            size: None,
        }
    }
}

impl Drop for PluginWindow {
    fn drop(&mut self) {
        let _ = self.events.send(HostEvent::Closed {
            plugin: self.plugin.clone(),
            window: self.id,
        });
    }
}

impl App for PluginWindow {
    fn title(&self) -> String {
        self.view
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .title
            .clone()
    }

    fn handle_key(&mut self, key: KeyEvent) -> AppEffect {
        let _ = self.events.send(HostEvent::Key {
            plugin: self.plugin.clone(),
            window: self.id,
            key,
        });
        AppEffect::None
    }

    fn handle_mouse(&mut self, event: MouseEvent) -> AppEffect {
        let kind = match event.kind {
            MouseKind::Down(_) => "down",
            MouseKind::Up(_) => "up",
            MouseKind::Drag(_) => "drag",
            MouseKind::ScrollUp => "scroll-up",
            MouseKind::ScrollDown => "scroll-down",
            _ => return AppEffect::None,
        };
        let _ = self.events.send(HostEvent::Mouse {
            plugin: self.plugin.clone(),
            window: self.id,
            kind,
            x: event.x,
            y: event.y,
        });
        AppEffect::None
    }

    fn render(&mut self, area: TuiRect, buf: &mut Buffer, _theme: &Theme) {
        let size = (area.width, area.height);
        if self.size != Some(size) {
            self.size = Some(size);
            let _ = self.events.send(HostEvent::Resize {
                plugin: self.plugin.clone(),
                window: self.id,
                cols: size.0,
                rows: size.1,
            });
        }
        let view = self.view.lock().unwrap_or_else(PoisonError::into_inner);
        for (row, line) in view.lines.iter().enumerate().take(usize::from(area.height)) {
            let y = area.y + u16::try_from(row).unwrap_or(u16::MAX);
            let mut x = area.x;
            for (text, style) in line {
                if x >= area.right() {
                    break;
                }
                let width = usize::from(area.right() - x);
                let (nx, _) = buf.set_stringn(x, y, text, width, tui_style(*style));
                x = nx;
            }
        }
    }
}

/// A running (or failed) plugin.
#[derive(Debug)]
pub(crate) struct PluginState {
    pub(crate) manifest: Manifest,
    pub(crate) token: Token,
    pub(crate) generation: u64,
    /// Stops the process (dropped: the process is killed).
    stop: Option<oneshot::Sender<()>>,
    /// Its endpoint, which goes with it.
    gate: Option<Gate>,
    /// It was started in the sandbox, however well that holds.
    pub(crate) sandboxed: bool,
    /// How well, where that is known for each.
    pub(crate) holds: Option<Holds>,
    /// The helper did not start it: the user knows why.
    pub(crate) refused: bool,
    /// The connection: its id and the lines to send.
    pub(crate) conn: Option<(u64, mpsc::UnboundedSender<String>)>,
    pub(crate) status: Option<Cells>,
    /// Registered commands: short name → description.
    pub(crate) commands: BTreeMap<String, String>,
    pub(crate) windows: BTreeMap<PaneId, SharedView>,
}

impl PluginState {
    pub(crate) fn running(&self) -> bool {
        self.stop.is_some()
    }

    /// Sends a JSON-RPC notification if connected.
    pub(crate) fn notify(&self, method: &str, params: serde_json::Value) {
        if let Some((_, tx)) = &self.conn {
            let msg = termos_core::wire::Request::notification(method, Some(params));
            let _ = tx.send(termos_core::wire::to_line(&msg));
        }
    }

    /// Forgets what the plugin showed; returns its windows (to close).
    pub(crate) fn clear_ui(&mut self) -> Vec<PaneId> {
        self.status = None;
        self.commands.clear();
        std::mem::take(&mut self.windows).into_keys().collect()
    }
}

/// A palette command offered by a plugin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginCommand {
    /// `<plugin>.<name>`.
    pub name: String,
    pub description: String,
    pub plugin: String,
}

/// Starts, tracks and stops plugin processes.
#[derive(Debug)]
pub(crate) struct PluginHost {
    dir: PathBuf,
    gates: Option<Gates>,
    /// Where each plugin's own writable folder is made.
    data: Option<PathBuf>,
    sandbox: Option<PluginSandbox>,
    /// It was asked how well the sandbox holds, and the answer.
    asked: bool,
    /// What plugins were given that are off the list was looked for.
    tidied: bool,
    pub(crate) holds: Option<Holds>,
    pub(crate) plugins: BTreeMap<String, PluginState>,
    /// Plugins that could not start; tried again only after a reload.
    failed: BTreeSet<String>,
    /// Those on the list. Shared with who takes back what others were given.
    enabled: Arc<Mutex<BTreeSet<String>>>,
    next_generation: u64,
    next_conn: u64,
    events: mpsc::UnboundedSender<HostEvent>,
}

/// Resolves the manifest's program: with a `/` relative to the plugin
/// directory, else looked up in `PATH`.
fn program_path(dir: &Path, program: &str) -> PathBuf {
    if Path::new(program).components().count() > 1 {
        dir.join(program)
    } else {
        PathBuf::from(program)
    }
}

impl PluginHost {
    pub(crate) fn new(dir: PathBuf, events: mpsc::UnboundedSender<HostEvent>) -> Self {
        Self {
            dir,
            gates: None,
            data: None,
            sandbox: None,
            asked: false,
            tidied: false,
            holds: None,
            plugins: BTreeMap::new(),
            failed: BTreeSet::new(),
            enabled: Arc::default(),
            next_generation: 1,
            next_conn: 1,
            events,
        }
    }

    pub(crate) fn events(&self) -> mpsc::UnboundedSender<HostEvent> {
        self.events.clone()
    }

    /// Each plugin gets a writable folder under `data`; with `sandbox`,
    /// plugins started from now on run in the agent sandbox through
    /// `termos sandbox run` (D-064).
    pub(crate) fn set_sandbox(&mut self, data: PathBuf, sandbox: Option<PluginSandbox>) {
        self.data = Some(data);
        self.sandbox = sandbox;
    }

    /// Plugins can run once the server listens: each through a gate.
    pub(crate) fn set_gates(&mut self, gates: Gates) {
        self.gates = Some(gates);
    }

    /// Asks once how well the sandbox holds; [`HostEvent::Holds`] says it.
    fn ask_how_it_holds(&mut self, sandbox: &PluginSandbox) {
        let Some(holds) = sandbox.holds else { return };
        if std::mem::replace(&mut self.asked, true) {
            return;
        }
        let (termos, events) = (sandbox.termos.clone(), self.events.clone());
        tokio::task::spawn_blocking(move || {
            let _ = events.send(HostEvent::Holds(holds(&termos)));
        });
    }

    /// What takes back what plugins were given that are off the list by the
    /// time it runs.
    fn takes_back(&self) -> Option<impl Fn() + Send + 'static> {
        let take_back = self.sandbox.as_ref()?.take_back?;
        let (root, enabled) = (self.data.clone()?, Arc::clone(&self.enabled));
        Some(move || {
            let still = |name: &str| {
                let all = enabled.lock().unwrap_or_else(PoisonError::into_inner);
                all.contains(name)
            };
            match take_back(&root, &still) {
                Ok(0) => {}
                Ok(n) => tracing::info!("took {n} folders back from plugins that are off"),
                Err(e) => tracing::warn!("cannot take back what plugins were given: {e}"),
            }
        })
    }

    /// Starts plugins newly enabled and stops those no longer enabled.
    /// `retry` also retries plugins that failed to start (after a config
    /// reload). Returns problems to show and the windows of stopped
    /// plugins.
    pub(crate) fn sync(&mut self, enabled: &[String], retry: bool) -> (Vec<String>, Vec<PaneId>) {
        if retry {
            self.failed.clear();
        }
        let mut problems = Vec::new();
        let mut closed = Vec::new();
        // Before any starts: what it is given now is not taken back.
        *self.enabled.lock().unwrap_or_else(PoisonError::into_inner) =
            enabled.iter().cloned().collect();
        let gone: Vec<String> = self
            .plugins
            .keys()
            .filter(|n| !enabled.contains(n))
            .cloned()
            .collect();
        for name in gone {
            if let Some(mut st) = self.plugins.remove(&name) {
                // One that runs takes back what it was given when it has ended.
                self.tidied &= st.running();
                closed.extend(st.clear_ui());
                tracing::info!("plugin {name} stopped (disabled)");
            }
        }
        let Some(gates) = self.gates.clone() else {
            if !enabled.is_empty() && retry {
                problems.push(
                    "plugins need the session socket; they start with the server daemon".into(),
                );
            }
            return (problems, closed);
        };
        // One can be off the list since the last server, or since it ended.
        if let Some(tidy) = self.takes_back().filter(|_| !self.tidied) {
            self.tidied = true;
            tokio::task::spawn_blocking(tidy);
        }
        let wanted: BTreeSet<&String> = enabled.iter().collect();
        for name in wanted {
            if self.plugins.contains_key(name) || self.failed.contains(name) {
                continue;
            }
            match self.start(name, &gates) {
                Ok(st) => {
                    self.plugins.insert(name.clone(), st);
                }
                Err(e) => {
                    self.failed.insert(name.clone());
                    problems.push(format!("plugin {name} not started: {e}"));
                }
            }
        }
        (problems, closed)
    }

    fn start(&mut self, name: &str, gates: &Gates) -> Result<PluginState, String> {
        if !valid_name(name) {
            return Err("invalid plugin name (lowercase letters, digits, - and _)".into());
        }
        let dir = self.dir.join(name);
        let manifest = load_manifest(&dir)?;
        let token = Token::generate().map_err(|e| format!("no random token: {e}"))?;
        let generation = self.next_generation;
        self.next_generation += 1;
        let program = program_path(&dir, &manifest.exec[0]);
        let own = match &self.data {
            Some(data) => {
                let own = data.join(name);
                std::fs::create_dir_all(&own)
                    .map_err(|e| format!("cannot create {}: {e}", own.display()))?;
                Some(own)
            }
            None => None,
        };
        let sandbox = self.sandbox.clone();
        let sandboxed = sandbox.is_some() && own.is_some();
        // Elsewhere nobody but the plugin says such things on stderr.
        let is_said = sandboxed && sandbox.as_ref().is_some_and(|s| s.holds.is_none());
        // Its pipe is open to its container, which the helper makes later.
        let container = own.as_deref().filter(|_| sandboxed);
        let container = container.and_then(container::for_plugin).and_then(|c| {
            container::sid(&c).unwrap_or_else(|e| {
                tracing::warn!("plugin {name}: {e}");
                None
            })
        });
        let gate = gates
            .open(Guest::Plugin(name.to_owned()), container.as_ref())
            .map_err(|e| format!("no endpoint for it: {e}"))?;
        let socket = &gate.endpoint;
        let mut cmd = match (sandbox, &own) {
            // The agent sandbox (D-064): the plugin's own data folder is
            // its workspace, its gate stays reachable, and the environment
            // (its token) is kept, but for the keys taken out below.
            (Some(sandbox), Some(own)) => {
                self.ask_how_it_holds(&sandbox);
                let mut c = tokio::process::Command::new(&sandbox.termos);
                c.args(["sandbox", "run", "--plugin", "--keep-env", "--workspace"])
                    .arg(own)
                    .arg("--keep")
                    .arg(socket);
                if manifest.permissions.network {
                    c.arg("--net");
                }
                c.arg("--").arg(&program).args(&manifest.exec[1..]);
                c
            }
            _ => {
                let mut c = tokio::process::Command::new(&program);
                c.args(&manifest.exec[1..]);
                c
            }
        };
        let set = std::env::vars_os().filter_map(|(k, _)| k.into_string().ok());
        let not_its = kept_from(set, &manifest.env);
        for k in &not_its {
            cmd.env_remove(k);
        }
        if !not_its.is_empty() {
            // Names only.
            tracing::info!(
                "plugin {name} does not get {} (`env` in its plugin.toml lets them in)",
                not_its.join(", ")
            );
        }
        if let Some(own) = &own {
            cmd.env(env::DATA, own);
        }
        cmd.current_dir(&dir)
            .env(env::SOCKET, socket)
            .env(env::TOKEN, token.expose())
            .env(env::NAME, name)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let mut running = Running::start(&mut cmd)
            .map_err(|e| format!("cannot run {}: {e}", manifest.exec[0]))?;
        let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
        let events = self.events.clone();
        let plugin = name.to_owned();
        let says = {
            let (events, plugin) = (events.clone(), plugin.clone());
            move |said| {
                let _ = events.send(HostEvent::Helper {
                    plugin: plugin.clone(),
                    generation,
                    said,
                });
            }
        };
        let tidy = self.takes_back();
        tokio::spawn(async move {
            // The sandbox does not start when a socket that it is to hide has
            // gone just now: it is asked for again, with those that are there.
            let mut tries = if sandboxed { 5 } else { 1 };
            let status = loop {
                tries -= 1;
                let said = running.child.stderr.take();
                let helper = is_said.then(|| says.clone());
                let log = tokio::spawn(log_stderr(said, plugin.clone(), helper));
                let status = tokio::select! {
                    status = running.child.wait() => status,
                    _ = &mut stop_rx => {
                        running.stop().await;
                        if let Some(tidy) = tidy {
                            tokio::task::spawn_blocking(tidy);
                        }
                        return;
                    }
                };
                // Also so that what the helper said is known before the end.
                let last = last_line(log).await.unwrap_or_default();
                let failed = matches!(&status, Ok(s) if s.code() == Some(1));
                // Bubblewrap says that it could not start it.
                if tries > 0 && failed && last.starts_with("bwrap: ") {
                    match Running::start(&mut cmd) {
                        Ok(r) => {
                            running = r;
                            continue;
                        }
                        Err(e) => break e.to_string(),
                    }
                }
                break match status {
                    Ok(s) => s
                        .code()
                        .map_or_else(|| s.to_string(), |c| format!("status {c}")),
                    Err(e) => e.to_string(),
                };
            };
            let _ = events.send(HostEvent::Exited {
                plugin,
                generation,
                status,
            });
        });
        tracing::info!("plugin {name} started");
        Ok(PluginState {
            manifest,
            token,
            generation,
            stop: Some(stop_tx),
            gate: Some(gate),
            sandboxed,
            holds: None,
            refused: false,
            conn: None,
            status: None,
            commands: BTreeMap::new(),
            windows: BTreeMap::new(),
        })
    }

    /// The plugin a hello token belongs to, if it is not connected yet, and is
    /// `name` where only that one is let in.
    pub(crate) fn connect(
        &mut self,
        name: Option<&str>,
        token: &str,
    ) -> Option<(String, u64, mpsc::UnboundedReceiver<String>)> {
        let conn_id = self.next_conn;
        let (name, st) = self
            .plugins
            .iter_mut()
            .filter(|(n, _)| name.is_none_or(|name| name == *n))
            .find(|(_, st)| st.running() && st.token.matches(token))?;
        if st.conn.is_some() {
            return None;
        }
        self.next_conn += 1;
        let (tx, rx) = mpsc::unbounded_channel();
        st.conn = Some((conn_id, tx));
        Some((name.clone(), conn_id, rx))
    }

    /// The process ended (`generation` guards against a newer launch).
    /// Returns the windows to close.
    pub(crate) fn exited(&mut self, name: &str, generation: u64) -> Option<Vec<PaneId>> {
        let st = self.plugins.get_mut(name)?;
        if st.generation != generation {
            return None;
        }
        st.stop = None;
        st.gate = None;
        st.conn = None;
        Some(st.clear_ui())
    }

    /// The connection closed. Returns the windows to close.
    pub(crate) fn disconnected(&mut self, name: &str, conn_id: u64) -> Vec<PaneId> {
        match self.plugins.get_mut(name) {
            Some(st) if st.conn.as_ref().is_some_and(|(id, _)| *id == conn_id) => {
                st.conn = None;
                st.clear_ui()
            }
            _ => Vec::new(),
        }
    }

    /// Every plugin's status widget, by plugin name.
    pub(crate) fn status_widgets(&self) -> Vec<Cells> {
        self.plugins
            .values()
            .filter_map(|st| st.status.clone())
            .collect()
    }

    /// Every registered command.
    pub(crate) fn commands(&self) -> Vec<PluginCommand> {
        self.plugins
            .iter()
            .flat_map(|(plugin, st)| {
                st.commands
                    .iter()
                    .map(move |(name, description)| PluginCommand {
                        name: format!("{plugin}.{name}"),
                        description: description.clone(),
                        plugin: plugin.clone(),
                    })
            })
            .collect()
    }
}

/// A command name a plugin may register: like a plugin name, and its full
/// name must not shadow a built-in command.
pub fn valid_command(plugin: &str, name: &str) -> Result<String, String> {
    let ok = !name.is_empty()
        && name.len() <= 48
        && name.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.')
        });
    if !ok {
        return Err(format!(
            "invalid command name \"{name}\" (lowercase letters, digits, -, _ and .)"
        ));
    }
    let full = format!("{plugin}.{name}");
    if full.parse::<Command>().is_ok() {
        return Err(format!("\"{full}\" is a built-in command"));
    }
    Ok(full)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_manifest(root: &Path, dir: &str, text: &str) -> PathBuf {
        let d = root.join(dir);
        std::fs::create_dir_all(&d).expect("mkdir");
        std::fs::write(d.join("plugin.toml"), text).expect("write");
        d
    }

    #[test]
    fn manifests_are_checked() {
        let root = tempfile::tempdir().expect("tempdir");
        let ok = write_manifest(
            root.path(),
            "clock",
            "name = \"clock\"\nversion = \"1.0\"\nexec = [\"./clock\", \"--big\"]\n[permissions]\nwindows = true\nstatus = true\n",
        );
        let m = load_manifest(&ok).expect("valid");
        assert_eq!(m.exec, ["./clock", "--big"]);
        assert_eq!(
            m.permissions,
            Permissions {
                windows: true,
                status: true,
                commands: false,
                notify: false,
                network: false
            }
        );
        let cases = [
            ("other", "name = \"clock\"\nexec = [\"x\"]\n", "must match"),
            ("empty", "name = \"empty\"\nexec = []\n", "exec"),
            (
                "typo",
                "name = \"typo\"\nexec = [\"x\"]\n[permissions]\nwindow = true\n",
                "window",
            ),
            (
                "Bad",
                "name = \"Bad\"\nexec = [\"x\"]\n",
                "invalid plugin name",
            ),
        ];
        for (dir, text, needle) in cases {
            let d = write_manifest(root.path(), dir, text);
            let err = load_manifest(&d).expect_err(dir);
            assert!(err.contains(needle), "{dir}: {err}");
        }
        assert!(load_manifest(&root.path().join("missing")).is_err());
    }

    #[test]
    fn a_manifest_names_the_keys_its_plugin_gets() {
        let root = tempfile::tempdir().expect("tempdir");
        let with = |dir: &str, env: &str| {
            let text = format!("name = \"{dir}\"\nexec = [\"x\"]\nenv = [{env}]\n");
            load_manifest(&write_manifest(root.path(), dir, &text))
        };
        let m = with("weather", "\"weather_api_key\"").expect("valid");
        for bad in ["", "A B", "A=B", "TERMOS", "termos_plugin_token"] {
            let e = with("bad", &format!("{bad:?}")).expect_err(bad);
            assert!(e.contains("env cannot name"), "{e}");
        }
        let set = ["PATH", "WEATHER_API_KEY", "OTHER_API_KEY", "SSH_AUTH_SOCK"];
        let set = || set.iter().map(|k| (*k).to_owned());
        let keys = ["OTHER_API_KEY", "SSH_AUTH_SOCK"];
        assert_eq!(kept_from(set(), &m.env), keys);
        assert_eq!(kept_from(set(), &[]).len(), 3);
    }

    #[test]
    fn who_is_not_wholly_held_is_named() {
        assert_eq!(Holds::Full.notice(&["clock"]), None);
        let partly = Holds::Partly("bubblewrap is not installed".into());
        assert_eq!(
            partly.notice(&["clock", "hello"]).as_deref(),
            Some(
                "Plugins are not wholly in the sandbox (bubblewrap is not installed): clock, hello can read your files and control TermOS."
            )
        );
        assert_eq!((partly.word(), Holds::Full.word()), ("partly", "full"));
    }

    #[test]
    fn the_sdk_speaks_the_server_protocol() {
        assert_eq!(
            termos_plugin::proto::PROTOCOL_VERSION,
            termos_core::wire::RPC_VERSION
        );
    }

    #[test]
    fn tokens_are_random_and_redacted() {
        let a = Token::generate().expect("token");
        let b = Token::generate().expect("token");
        assert_ne!(a, b);
        assert_eq!(a.expose().len(), 32);
        assert!(a.matches(a.expose()));
        assert!(!a.matches(b.expose()));
        assert!(!a.matches(""));
        assert_eq!(format!("{a:?}"), "Token(<redacted>)");
    }

    #[test]
    fn styled_text_and_names() {
        let line = Line::Styled(vec![
            Span::new("a\u{7}b").fg("red").bold(),
            Span::new("c").bg("#102030"),
            Span::new("d").fg("no-such-colour"),
        ]);
        let cells = to_cells(&line);
        assert_eq!(cells[0].0, "ab");
        assert_eq!(cells[0].1.fg, Color::Indexed(1));
        assert!(cells[0].1.attrs.contains(Attrs::BOLD));
        assert_eq!(cells[1].1.bg, Color::rgb(0x10, 0x20, 0x30));
        assert_eq!(cells[2].1.fg, Color::Default);
        let cut = truncate_cells(cells, 2);
        assert_eq!(cut.iter().map(|c| c.0.as_str()).collect::<String>(), "ab");
        assert_eq!(truncate_cells(to_cells(&Line::from("界界")), 3)[0].0, "界");

        assert!(valid_name("my-plugin_2"));
        assert!(!valid_name("My"));
        assert!(!valid_name("../x"));
        assert_eq!(valid_command("clock", "toggle"), Ok("clock.toggle".into()));
        assert!(valid_command("clock", "Toggle").is_err());
        assert!(
            valid_command("pane", "split-right").is_err(),
            "shadows a built-in"
        );
        assert_eq!(
            program_path(Path::new("/p"), "./run"),
            PathBuf::from("/p/./run")
        );
        assert_eq!(
            program_path(Path::new("/p"), "python3"),
            PathBuf::from("python3")
        );
    }
}
