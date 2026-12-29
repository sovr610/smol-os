// SPDX-License-Identifier: GPL-3.0-or-later
//! An agent session: the loop behind an agent window (ARCHITECTURE.md
//! §11, D-059).
//!
//! Each window runs its session on a thread of its own with a
//! single-threaded tokio runtime, so a slow provider or a long command
//! never stalls the desktop, and a closed window leaves nothing behind.
//! The loop: stream the model's reply → collect its tool calls → ask the
//! permission engine → ask the user when it says so → run the call (in
//! the sandbox) → send the results back → repeat until the model stops.
//! Esc cancels whatever is running. The window and the loop share a
//! [`View`]; the loop changes it and wakes the window.

mod project;
mod servers;
mod summary;

pub use servers::Shown;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use secrecy::SecretString;
use termos_core::agents::{
    Act, Agents, Answer as Said, Asks, Key, Kind, Place, Question, QuestionId, Row, Seat, State,
    Used,
};
use termos_core::app::{AppAttention, AppWaker};
use termos_core::config::agents::{
    AgentsConfig, Price, ProfileConfig, ProviderConfig, SecretStoreKind, Summaries,
};
use termos_core::config::models::human_bytes;
use termos_core::journal::{self, Journal};
use termos_core::paths::Paths;
use termos_core::rules::Source;
use termos_core::runs::RunLogs;
use termos_core::turns::{Moment, Turn, TurnHook};
use termos_term::{AlacrittyVt, VtBackend};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use crate::audit::{self, AuditLog, Event};
use crate::history::{self, Saved};
use crate::mcp;
use crate::policy::{Confinement, Decision, Policy, SessionApprovals};
use crate::provider::{
    self, Block, ChatRequest, Delta, ErrorKind, Message, ModelInfo, Provider, ProviderError, Reply,
    Role, StopReason, Usage,
};
use crate::redact::Redactor;
use crate::room::{self, Kept, Talk};
use crate::sandbox;
use crate::secrets::{SecretError, SecretStore};
use crate::tools::{Call, Headless, Output, Preview, SandboxSetup, Skills, Toolbox};

/// Rounds of tool calls one message may lead to before the loop stops
/// and asks the user to continue.
const MAX_ROUNDS: usize = 60;
/// Tries for a request the provider could not take right now.
const TRIES: u32 = 4;
/// How often a conversation that is too long is made shorter for one answer.
const SHORTER: u32 = 2;
/// The most tokens for a reply where neither the config nor the model says.
const REPLY: u64 = 32_000;
/// Size of a command's terminal in the window.
pub const TERM_COLS: u16 = 100;
pub const TERM_ROWS: u16 = 12;

/// What the window shows. Changed by the session, read by the window.
#[derive(Debug)]
pub struct View {
    pub phase: Phase,
    pub items: Vec<Item>,
    /// What is happening now ("thinking…", "retrying in 4s").
    pub status: String,
    pub provider: String,
    pub model: String,
    pub profile: String,
    pub workspace: PathBuf,
    pub usage: Usage,
    /// US dollars so far, when the model's prices are known.
    pub cost: Option<f64>,
    /// How long the conversation is, in tokens as its provider counts them,
    /// and how much the model takes: each when it is known.
    pub used: Option<u64>,
    pub window: Option<u32>,
    /// It is too long for the model, and nothing more of it can be left out.
    pub full: bool,
    /// Then: what the user said last has no answer, and can be taken back.
    pub takes_back: bool,
    /// The sandbox in words, and how much it holds.
    pub sandbox: String,
    pub confinement: Confinement,
    pub session_id: String,
    /// The last turn finished in this window and nothing was asked since:
    /// the first line of its answer (not of a conversation resumed).
    pub finished: Option<String>,
    /// The last turn ended without an answer, and nothing was asked since: the
    /// first line of why.
    pub failed: Option<String>,
    /// The MCP server where the user has to sign in first, before the agent
    /// can use it.
    pub sign_in: Option<String>,
    /// The user has looked since it last came to where it is.
    pub seen: bool,
    /// The window's pane.
    pub place: Option<Place>,
    /// Bumped on every change.
    pub generation: u64,
}

impl View {
    fn new(profile: &str, workspace: PathBuf) -> Self {
        Self {
            phase: Phase::Starting,
            items: Vec::new(),
            status: "starting…".into(),
            provider: String::new(),
            model: String::new(),
            profile: profile.to_owned(),
            workspace,
            usage: Usage::default(),
            cost: None,
            used: None,
            window: None,
            full: false,
            takes_back: false,
            sandbox: String::new(),
            confinement: Confinement::None,
            session_id: String::new(),
            finished: None,
            failed: None,
            sign_in: None,
            seen: false,
            place: None,
            generation: 0,
        }
    }

    /// Whether the window wants the user (D-132).
    pub fn attention(&self) -> Option<AppAttention> {
        let you = |m: &str| Some(AppAttention::NeedsYou(m.to_owned()));
        match &self.phase {
            Phase::Confirm(p) => you(&format!("asks to run: {}", p.summary)),
            Phase::NeedPassphrase { .. } => you("needs the secrets file's passphrase"),
            Phase::PickProvider { .. } => you("asks which provider to use"),
            Phase::PickModel { .. } => you("asks which model to use"),
            Phase::UseRules { .. } => you("asks whether to use the project's rules for agents"),
            Phase::Summarise { .. } => you("asks whether to summarise"),
            Phase::Question(q) => you(&format!("the MCP server {} asks something", q.server)),
            Phase::Failed(why) => you(why.lines().next().unwrap_or_default()),
            Phase::Ready => match &self.failed {
                Some(why) => Some(AppAttention::Failed(why.clone())),
                None => self.finished.clone().map(AppAttention::Done),
            },
            Phase::Starting | Phase::Busy => None,
        }
    }

    /// What it is doing, for the list of agents.
    fn state(&self) -> State {
        match &self.phase {
            Phase::Confirm(_)
            | Phase::NeedPassphrase { .. }
            | Phase::PickProvider { .. }
            | Phase::PickModel { .. }
            | Phase::UseRules { .. }
            | Phase::Summarise { .. }
            | Phase::Question(_) => State::Asks,
            Phase::Failed(_) if !self.seen => State::Failed,
            Phase::Ready if self.failed.is_some() && !self.seen => State::Failed,
            Phase::Ready if self.finished.is_some() => State::Finished { seen: self.seen },
            Phase::Failed(_) | Phase::Ready => State::Idle,
            Phase::Starting | Phase::Busy => State::WORKING,
        }
    }

    /// Its last answer, when the last turn ended in this window and nothing
    /// was asked since (D-139).
    pub fn last_words(&self) -> Option<std::sync::Arc<str>> {
        self.finished.as_ref()?;
        self.items.iter().rev().find_map(|i| match i {
            Item::Assistant { text, .. } if !text.trim().is_empty() => Some(text.as_str().into()),
            _ => None,
        })
    }

    fn turn_finished(&mut self) {
        let answer = self.items.iter().rev().find_map(|i| match i {
            Item::Assistant { text, .. } => text.lines().map(str::trim).find(|l| !l.is_empty()),
            _ => None,
        });
        self.finished = Some(answer.unwrap_or_default().to_owned());
    }

    fn turn_failed(&mut self) {
        let why = self.items.iter().rev().find_map(|i| match i {
            Item::Error(e) => e.lines().next(),
            _ => None,
        });
        self.failed = Some(why.unwrap_or_default().to_owned());
    }

    /// The text item being streamed, started if needed.
    fn streaming_text(&mut self, thinking: bool) -> &mut String {
        let open = matches!(
            (self.items.last(), thinking),
            (Some(Item::Assistant { done: false, .. }), false)
                | (Some(Item::Thinking { done: false, .. }), true)
        );
        if !open {
            self.items.push(if thinking {
                Item::Thinking {
                    text: String::new(),
                    done: false,
                }
            } else {
                Item::Assistant {
                    text: String::new(),
                    done: false,
                }
            });
        }
        match self.items.last_mut() {
            Some(Item::Assistant { text, .. } | Item::Thinking { text, .. }) => text,
            _ => unreachable!("an open text item was just ensured"),
        }
    }

    fn close_streams(&mut self) {
        for item in &mut self.items {
            if let Item::Assistant { done, .. } | Item::Thinking { done, .. } = item {
                *done = true;
            }
        }
    }

    fn tool_mut(&mut self, id: &str) -> Option<&mut ToolItem> {
        self.items.iter_mut().rev().find_map(|i| match i {
            Item::Tool(t) if t.id == id => Some(&mut **t),
            _ => None,
        })
    }
}

/// Where the session is.
#[derive(Debug, Clone, PartialEq)]
pub enum Phase {
    Starting,
    /// The secrets file must be unlocked.
    NeedPassphrase {
        /// Only for this MCP server: it goes on without it, too
        /// ([`Input::WithoutServer`]).
        server: Option<String>,
        error: Option<String>,
    },
    /// Several providers and no profile naming one.
    PickProvider {
        names: Vec<String>,
    },
    /// Pick a model from the provider's list (or type one when the list
    /// could not be fetched: `error` says why).
    PickModel {
        models: Vec<ModelInfo>,
        error: Option<String>,
    },
    /// Whether the agent may have what the project has for agents.
    UseRules {
        /// In words, with the files.
        what: String,
        question: QuestionId,
    },
    /// Whether the agent may summarise its older turns: the conversation is
    /// nearly as long as the model takes, in tokens.
    Summarise {
        used: u64,
        window: u64,
        question: QuestionId,
    },
    /// Waiting for a message.
    Ready,
    /// A turn is running.
    Busy,
    /// A tool call waits for the user.
    Confirm(Box<Pending>),
    /// A tool runs, and its MCP server asks the user something.
    Question(Box<Shown>),
    /// The session cannot go on.
    Failed(String),
}

/// A tool call waiting for approval.
#[derive(Debug, Clone, PartialEq)]
pub struct Pending {
    pub call_id: String,
    /// The question in the list of agents; an answer names it.
    pub question: Question,
    pub tool: String,
    /// One line about the call (`cargo test`, `edit src/lib.rs`).
    pub summary: String,
    /// Why it asks.
    pub why: String,
    /// "Allow for this session" may be offered.
    pub remember: bool,
    pub preview: Preview,
}

/// One entry of the transcript.
#[derive(Debug)]
pub enum Item {
    User(String),
    Assistant {
        text: String,
        done: bool,
    },
    Thinking {
        text: String,
        done: bool,
    },
    Tool(Box<ToolItem>),
    /// The agent's own notes, which it reads in place of its older turns. Not
    /// something it said to the user.
    Summary(String),
    Notice(String),
    Error(String),
}

#[derive(Debug)]
pub struct ToolItem {
    pub id: String,
    pub tool: String,
    pub summary: String,
    pub state: ToolState,
    /// The first lines of the result.
    pub result: Option<String>,
    /// A running or finished command's terminal.
    pub term: Option<AlacrittyVt>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolState {
    Asking,
    Running,
    Done,
    Failed,
    Denied(String),
    Cancelled,
}

/// What the window sends the session.
#[derive(Debug)]
pub enum Input {
    Send(String),
    /// Approve the call that asks `question` (`remember`: for the rest of
    /// the session). An answer to another question does nothing.
    Approve {
        question: QuestionId,
        remember: bool,
    },
    Deny {
        question: QuestionId,
    },
    Cancel,
    Passphrase(SecretString),
    /// No passphrase now, where it is only for an MCP server.
    WithoutServer,
    Provider(String),
    Model(String),
    /// The answer to [`Phase::UseRules`].
    UseRules {
        question: QuestionId,
        yes: bool,
    },
    /// The answer to [`Phase::Summarise`].
    Summarise {
        question: QuestionId,
        yes: bool,
    },
    /// The answer to [`Phase::Question`]. That nobody decides counts for all
    /// that wait.
    Answer {
        question: QuestionId,
        answer: mcp::questions::Answer,
    },
    /// The user has looked: they may have signed in ([`View::sign_in`]).
    Look,
    /// Takes back what the user said last, when it has no answer
    /// ([`View::takes_back`]).
    TakeBack,
    Close,
}

/// Everything a session needs to start.
#[derive(Clone)]
pub struct Launch {
    pub agents: AgentsConfig,
    pub secrets: Arc<SecretSlot>,
    pub paths: Paths,
    pub profile: String,
    pub workspace: PathBuf,
    /// Resume this saved conversation.
    pub resume: Option<String>,
    /// The `termos` binary (the sandbox helper; it also starts the model
    /// router for `local` providers).
    pub helper: Option<PathBuf>,
    /// The config file the server reads (passed on to the model router).
    pub config_file: Option<PathBuf>,
    pub home: Option<PathBuf>,
    /// Where pane recordings go, if the config says so: hidden from its
    /// commands.
    pub record_dir: Option<PathBuf>,
    /// The command center's history: usage, tool decisions, start and end
    /// (D-093).
    pub journal: Option<Arc<Journal>>,
    /// The list of agents, in which it is while it runs.
    pub list: Option<Agents>,
    /// The provider and model, over the profile's.
    pub provider: Option<String>,
    pub model: Option<String>,
    /// No one is there to answer (`termos agent ask`, D-098; harness
    /// tasks, D-100): what the session may do by itself, and what it would
    /// ask is an error or a refusal instead.
    pub headless: crate::tools::Headless,
    /// Told where each turn begins and ends (the undo, D-141). Not for a
    /// headless session: its project is a worktree, or it changes nothing.
    pub turns: Option<TurnHook>,
    /// Where the project's rules and skills come from. A window asks the user
    /// when nobody has yet; a headless session goes without them then.
    pub rules: Option<Arc<dyn Source>>,
    /// Folders with skills of the user's own.
    pub skills: Vec<PathBuf>,
}

/// The folder of skills that the user's agents share, for [`Launch::skills`].
pub fn own_skills(home: Option<&std::path::Path>) -> Vec<PathBuf> {
    let folder = home.map(|h| h.join(termos_core::skills::FOLDER));
    folder.into_iter().collect()
}

impl std::fmt::Debug for Launch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Launch")
            .field("profile", &self.profile)
            .field("workspace", &self.workspace)
            .finish_non_exhaustive()
    }
}

/// The server's secret store, opened on first use (opening may ask the
/// keyring service, a D-Bus call) and shared by every window, so the
/// secrets file is unlocked once.
pub struct SecretSlot {
    kind: SecretStoreKind,
    data_dir: PathBuf,
    store: OnceLock<Arc<SecretStore>>,
}

impl SecretSlot {
    pub fn new(kind: SecretStoreKind, data_dir: PathBuf) -> Self {
        Self {
            kind,
            data_dir,
            store: OnceLock::new(),
        }
    }

    /// A slot holding an already opened store (tests).
    pub fn with(store: SecretStore) -> Self {
        let slot = Self::new(SecretStoreKind::File, PathBuf::new());
        let _ = slot.store.set(Arc::new(store));
        slot
    }

    pub fn get(&self) -> Arc<SecretStore> {
        Arc::clone(
            self.store
                .get_or_init(|| Arc::new(SecretStore::open(self.kind, &self.data_dir))),
        )
    }
}

/// The window's end of a session.
#[derive(Clone)]
pub struct Handle {
    pub view: Arc<Mutex<View>>,
    pub input: mpsc::UnboundedSender<Input>,
    waker: Arc<Mutex<Option<AppWaker>>>,
    listed: Option<Weak<Listed>>,
}

impl std::fmt::Debug for Handle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("agent::Handle")
    }
}

impl Handle {
    pub fn set_waker(&self, waker: AppWaker) {
        if let Ok(mut w) = self.waker.lock() {
            *w = Some(waker);
        }
    }

    pub fn send(&self, input: Input) {
        let _ = self.input.send(input);
    }

    /// The window's pane, for the list of agents.
    pub fn placed(&self, place: &Place) {
        if let Ok(mut v) = self.view.lock() {
            v.place = Some(place.clone());
        }
        self.list();
    }

    /// The user looked at the window.
    pub fn seen(&self) {
        let new = self
            .view
            .lock()
            .is_ok_and(|mut v| !std::mem::replace(&mut v.seen, true));
        if new {
            self.list();
        }
    }

    fn list(&self) {
        if let Some(l) = self.listed.as_ref().and_then(Weak::upgrade) {
            l.write(&self.view);
        }
    }
}

/// The session's row in the list of agents, gone when the session is.
struct Listed {
    seat: Seat,
    row: Mutex<Row>,
}

impl Listed {
    fn new(agents: &Agents, input: &mpsc::UnboundedSender<Input>) -> Self {
        // Weak: the session ends when its window is gone.
        let input = input.downgrade();
        let seat = agents.seat_with(move |act| {
            let Some(input) = input.upgrade() else {
                return false;
            };
            let sent = input.send(match act {
                // It asks for no address, so nobody can say this.
                Act::Answer(_, Said::Always) => return false,
                Act::Answer(question, Said::Allow) => Input::Approve {
                    question,
                    remember: false,
                },
                Act::Answer(question, Said::Deny) => Input::Deny { question },
                Act::Stop(_) => Input::Cancel,
            });
            sent.is_ok()
        });
        Self {
            seat,
            row: Mutex::new(Row::new(
                Key::fresh(),
                Kind::Own,
                "termos",
                State::WORKING,
                Instant::now(),
            )),
        }
    }

    /// Brings the row up to date. Whoever calls last has read last.
    fn write(&self, view: &Mutex<View>) {
        let Ok(mut row) = self.row.lock() else {
            return;
        };
        let Ok(v) = view.lock() else {
            return;
        };
        let state = v.state();
        if state != row.state {
            row.state = state;
            row.since = Instant::now();
        }
        row.question = match (&v.phase, v.attention()) {
            (Phase::Confirm(p), _) => Some(p.question.clone()),
            (_, Some(AppAttention::NeedsYou(what))) if state == State::Asks => {
                let now = Question::new(Asks::Other, &what);
                let same = row.question.take().filter(|q| q.text() == now.text());
                Some(same.unwrap_or(now))
            }
            _ => None,
        };
        row.account = Some(v.profile.clone());
        row.conversation = Some(v.session_id.clone()).filter(|id| !id.is_empty());
        row.place.clone_from(&v.place);
        row.folder = Some(v.workspace.clone());
        if !v.model.is_empty() {
            row.model = format!("{}/{}", v.provider, v.model);
        }
        if row.title().is_empty()
            && let Some(first) = v.items.iter().find_map(|i| match i {
                Item::User(text) => Some(text),
                _ => None,
            })
        {
            row.set_title(first);
        }
        row.used = Some(Used {
            tokens: v.usage.total(),
            cost: v.cost,
        });
        row.can_stop = matches!(
            v.phase,
            Phase::Starting | Phase::Busy | Phase::Confirm(_) | Phase::Question(_)
        );
        drop(v);
        self.seat.set(vec![row.clone()]);
    }
}

/// Starts a session on its own thread.
pub fn start(launch: Launch) -> std::io::Result<Handle> {
    let view = Arc::new(Mutex::new(View::new(
        &launch.profile,
        launch.workspace.clone(),
    )));
    let (tx, rx) = mpsc::unbounded_channel();
    let waker: Arc<Mutex<Option<AppWaker>>> = Arc::new(Mutex::new(None));
    let listed = launch.list.as_ref().map(|a| {
        let listed = Arc::new(Listed::new(a, &tx));
        listed.write(&view);
        listed
    });
    let handle = Handle {
        view: Arc::clone(&view),
        input: tx,
        waker: Arc::clone(&waker),
        listed: listed.as_ref().map(Arc::downgrade),
    };
    let shared = Shared {
        view,
        waker,
        listed,
    };
    std::thread::Builder::new()
        .name("termos-agent".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    shared.update(|v| v.phase = Phase::Failed(format!("cannot start: {e}")));
                    return;
                }
            };
            rt.block_on(run(launch, shared, rx));
        })?;
    Ok(handle)
}

/// What a headless session's model is told, after the system prompt.
const HEADLESS_NOTE: &str = "\n\nAnother program asked you this (`termos agent ask`), and no one is there \
     to answer your questions. You can read, list and search files; you cannot change files, run \
     commands or fetch anything, and a call that would need approval is refused. Answer directly \
     and completely in plain text: your reply is the whole result.";

/// What a harness task's model is told, after the system prompt.
const UNATTENDED_NOTE: &str = "\n\nThis is one task of a larger plan, run by TermOS's harness, and no one \
     is there to answer your questions or approve anything. You can read and change files in the \
     workspace and run the allowed commands; anything else is refused. Do the task completely, then \
     end with a short summary of what you changed and anything left undone: it is passed to the \
     tasks that follow.";

/// What the user reads for the system prompt of a conversation that began
/// with another one.
const NEW_INSTRUCTIONS: &str = room::INSTRUCTIONS;

/// A headless ask's result.
#[derive(Debug, Clone, PartialEq)]
pub struct Answer {
    /// What the model answered (its text after the question).
    pub text: String,
    /// Why it is not all of the answer, when it was cut off.
    pub cut_off: Option<String>,
    pub provider: String,
    pub model: String,
    pub usage: Usage,
    /// US dollars, when the model's prices are known.
    pub cost: Option<f64>,
    /// The saved conversation (`[agents] history`), which a window can
    /// continue.
    pub session: String,
    /// Notices and errors on the way: retries, limits, refused calls.
    pub notes: Vec<String>,
    /// The calls that were refused, and why.
    pub refused: Vec<String>,
}

/// Runs one question with no one there to answer the session
/// (`termos agent ask`, D-098; a harness task, D-100): read-only unless
/// `launch.headless` allows edits, and every choice it would ask for is an
/// error instead. `progress` sees the view after each change.
pub async fn ask(
    mut launch: Launch,
    prompt: String,
    progress: impl Fn(&View) + Send + Sync + 'static,
) -> Result<Answer, String> {
    if launch.headless == Headless::Off {
        launch.headless = Headless::ReadOnly;
    }
    let view = Arc::new(Mutex::new(View::new(
        &launch.profile,
        launch.workspace.clone(),
    )));
    let watched = Arc::clone(&view);
    let waker = AppWaker::new(move || {
        if let Ok(v) = watched.lock() {
            progress(&v);
        }
    });
    let shared = Shared {
        view: Arc::clone(&view),
        waker: Arc::new(Mutex::new(Some(waker))),
        listed: None,
    };
    // Nothing is sent: a headless session waits for no answer. The sender
    // stays open, or the session would take its end for a closed window.
    let (_open, mut rx) = mpsc::unbounded_channel();
    let mut session = Session::begin(&launch, &shared, &mut rx)
        .await
        .map_err(|e| e.unwrap_or_else(|| "the session ended".into()))?;
    let turn = session.turn(prompt, &mut rx).await;
    session.end().await;
    let (failed, cut) = match turn {
        Ok(()) => (false, false),
        Err(Interrupt::Failed) => (true, false),
        Err(Interrupt::CutOff) => (false, true),
        Err(Interrupt::Cancelled | Interrupt::Closed) => return Err("the session ended".into()),
    };
    let v = view
        .lock()
        .map_err(|_| "the session's view is gone".to_owned())?;
    let start = v
        .items
        .iter()
        .rposition(|i| matches!(i, Item::User(_)))
        .map_or(0, |i| i + 1);
    // The answer is the model's last reply: what it said after its last
    // tool call (before it, it was working).
    let last_tool = v.items[start..]
        .iter()
        .rposition(|i| matches!(i, Item::Tool(_)))
        .map_or(start, |i| start + i + 1);
    let mut texts = Vec::new();
    let mut notes = Vec::new();
    let mut errors = Vec::new();
    let mut refused = Vec::new();
    for (n, item) in v.items.iter().enumerate().skip(start) {
        match item {
            Item::Assistant { text, .. } if n >= last_tool && !text.trim().is_empty() => {
                texts.push(text.trim().to_owned());
            }
            Item::Notice(n) => notes.push(n.clone()),
            Item::Summary(_) => {
                notes.push("The agent summarised its earlier work to go on.".into());
            }
            Item::Error(e) => errors.push(e.clone()),
            Item::Tool(t) => {
                if let ToolState::Denied(why) = &t.state {
                    let what = format!("{} refused: {why}", t.summary);
                    notes.push(what.clone());
                    refused.push(what);
                }
            }
            _ => {}
        }
    }
    // What was said before the answer broke off is no answer.
    if failed || texts.is_empty() {
        let mut why = errors;
        why.extend(notes);
        return Err(if why.is_empty() {
            "the model gave no answer".into()
        } else {
            why.join("; ")
        });
    }
    let cut_off = if cut { errors.pop() } else { None };
    notes.extend(errors);
    Ok(Answer {
        text: texts.join("\n\n"),
        cut_off,
        provider: v.provider.clone(),
        model: v.model.clone(),
        usage: v.usage,
        cost: v.cost,
        session: v.session_id.clone(),
        notes,
        refused,
    })
}

/// The session's side of the shared view.
#[derive(Clone)]
pub struct Shared {
    view: Arc<Mutex<View>>,
    waker: Arc<Mutex<Option<AppWaker>>>,
    listed: Option<Arc<Listed>>,
}

impl Shared {
    pub fn update(&self, f: impl FnOnce(&mut View)) {
        if let Ok(mut v) = self.view.lock() {
            f(&mut v);
            v.generation += 1;
        }
        if let Some(l) = &self.listed {
            l.write(&self.view);
        }
        if let Ok(w) = self.waker.lock()
            && let Some(w) = w.as_ref()
        {
            w.wake();
        }
    }

    fn phase(&self, phase: Phase, status: &str) {
        self.update(|v| {
            v.phase = phase;
            v.seen = false;
            status.clone_into(&mut v.status);
        });
    }

    fn notice(&self, text: impl Into<String>) {
        let text = text.into();
        self.update(|v| v.items.push(Item::Notice(text)));
    }

    fn error(&self, text: impl Into<String>) {
        let text = text.into();
        self.update(|v| v.items.push(Item::Error(text)));
    }
}

/// Why a turn ended early.
enum Interrupt {
    Cancelled,
    Closed,
    /// The provider gave no answer, or not all of one; the user was told why.
    Failed,
    /// The answer reached a limit in the middle; the user was told which.
    CutOff,
}

async fn run(launch: Launch, shared: Shared, mut rx: mpsc::UnboundedReceiver<Input>) {
    let mut session = match Session::begin(&launch, &shared, &mut rx).await {
        Ok(s) => s,
        Err(Some(why)) => {
            shared.phase(Phase::Failed(why), "");
            // Keep the thread until the window closes, so it can show why.
            while let Some(i) = rx.recv().await {
                if matches!(i, Input::Close) {
                    break;
                }
            }
            return;
        }
        Err(None) => return,
    };
    shared.phase(Phase::Ready, "");
    while let Some(input) = rx.recv().await {
        match input {
            Input::Send(text) => {
                shared.update(|v| (v.finished, v.failed) = (None, None));
                shared.phase(Phase::Busy, "thinking…");
                session.tell_turn(Moment::Begins).await;
                let turn = session.turn(text, &mut rx).await;
                session.tell_turn(Moment::Ends).await;
                match turn {
                    Ok(()) => {
                        shared.update(View::turn_finished);
                        shared.phase(Phase::Ready, "");
                    }
                    Err(Interrupt::Cancelled) => {
                        shared.notice("cancelled");
                        shared.phase(Phase::Ready, "");
                    }
                    Err(Interrupt::Failed | Interrupt::CutOff) => {
                        shared.update(View::turn_failed);
                        shared.phase(Phase::Ready, "");
                    }
                    Err(Interrupt::Closed) => break,
                }
            }
            Input::TakeBack => session.take_back(),
            Input::Look => {
                if session.look_at_servers(false, &mut rx).await.is_err() {
                    break;
                }
            }
            Input::Close => break,
            _ => {}
        }
    }
    session.end().await;
}

struct Session {
    shared: Shared,
    id: String,
    provider: Arc<dyn Provider>,
    provider_name: String,
    /// As the config has it.
    provider_cfg: ProviderConfig,
    model: String,
    price: Option<Price>,
    /// The one in the list of models, once that is there.
    listed_price: Arc<OnceLock<Price>>,
    /// The model's window when the conversation was saved.
    saved_window: Option<u32>,
    /// It is smaller than this: how long the shortest request was that was
    /// refused without a number.
    less_than: Option<u64>,
    /// Asks for the list of models; ends with the session.
    listing: JoinSet<()>,
    /// The router's list says for sure how much a model takes once it runs.
    list_after_answer: bool,
    /// The one the conversation began with, unless its tools are others now.
    system: String,
    /// What it would be now, until the next message.
    new_system: Option<String>,
    tools: Toolbox,
    servers: servers::Servers,
    tools_hash: String,
    /// Until the next message.
    project: Option<project::FromProject>,
    /// Which rules the model knows (`Saved::rules`).
    rules_told: Option<String>,
    approvals: SessionApprovals,
    talk: Talk,
    /// The server counts the room for the reply as if it were used.
    tight: bool,
    /// How many tokens it read for the answer before, in this turn.
    last_read: Option<u64>,
    told: Told,
    summaries: Summaries,
    /// The model wrote no notes, in this turn: they are not asked for again
    /// before the conversation would end.
    no_notes: bool,
    /// The user wants none for now; `true`: in this turn not even where the
    /// conversation ends without one.
    said_no: Option<bool>,
    usage: Usage,
    audit: Option<AuditLog>,
    history_dir: Option<PathBuf>,
    created: String,
    /// When something was last said, by either side.
    updated: String,
    /// Something was said since it was opened.
    spoken: bool,
    profile: String,
    workspace: PathBuf,
    journal: Option<Arc<Journal>>,
    /// Nobody talks to it.
    headless: bool,
    turns: Option<TurnHook>,
}

/// What the user has been told of the conversation's length, so that it is not
/// said each time.
#[derive(Debug, Default)]
struct Told {
    /// In this turn: old results are left out.
    left_out: bool,
    /// The provider leaves them out by itself.
    cleared: bool,
    /// The server does not read all it is sent, and says nothing.
    read_less: bool,
    /// Then: nothing more can be left out, so each answer is as bad.
    full: bool,
}

/// Waits for an input the predicate accepts; `None` when the window
/// closed.
async fn wait_for<T>(
    rx: &mut mpsc::UnboundedReceiver<Input>,
    mut accept: impl FnMut(Input) -> Option<T>,
) -> Option<T> {
    while let Some(i) = rx.recv().await {
        if matches!(i, Input::Close) {
            return None;
        }
        if let Some(t) = accept(i) {
            return Some(t);
        }
    }
    None
}

/// The system prompt: TermOS's instructions, then the profile's.
fn system_prompt(
    workspace: &std::path::Path,
    caps: &sandbox::Capabilities,
    profile: &ProfileConfig,
) -> String {
    let sandbox_line = caps.describe(profile.sandbox);
    let held = caps.confinement(profile.sandbox);
    let seatbelt = caps.seatbelt && held == Confinement::Full;
    // Only bubblewrap makes a `/tmp` for one command alone.
    let tmp = if caps.appcontainer {
        "temporary files go into %TEMP%"
    } else if caps.bwrap.is_some() {
        "/tmp is private"
    } else {
        "temporary files go into $TMPDIR (not /tmp)"
    };
    let commands = match held {
        Confinement::Full | Confinement::Partial => format!(
            "Commands run in a sandbox ({sandbox_line}): the workspace is writable, {tmp}, and there is \
             no network unless you set network=true on run_command, which the user must approve."
        ),
        Confinement::None => format!(
            "Commands run without a sandbox ({sandbox_line}): they can change every file of the user's, so \
             keep to the workspace. The user must approve each one; set network=true on those that need it."
        ),
    };
    let mut s = format!(
        "You are an AI agent in TermOS, a terminal desktop, working on the user's project.\n\
         Workspace: {}. Relative paths start there. System: {} ({}).\n\
         Look before you change anything; keep changes small and say briefly what you did.\n\
         Every tool call goes through TermOS's permission engine, and the user may approve or refuse it. \
         If a call is refused, do not try to get around the refusal; ask the user instead.\n\
         {commands}",
        workspace.display(),
        std::env::consts::OS,
        std::env::consts::ARCH,
    );
    // Their own messages name a setting of the kernel that would help
    // elsewhere, and an agent would propose to change it (D-167).
    if cfg!(target_os = "linux") && profile.sandbox != termos_core::config::agents::SandboxMode::Off
    {
        s.push_str(
            " Profilers that count hardware events (perf, rr), containers and other sandboxes do not \
             work there, whatever their error message suggests: do not change system settings for them.",
        );
    }
    if seatbelt {
        s.push_str(
            " Without the network no server there can be reached, not on 127.0.0.1 either. What is refused \
             says \"Operation not permitted\": files outside the workspace, Unix sockets (Docker, ssh-agent), \
             the keychain, keys to push or sign with, the clipboard, `open`, ps, and other sandboxes \
             (Homebrew; `swift build` needs --disable-sandbox, and fails with Xcode 27), the simulator. \
             Leave these to the user.",
        );
    }
    if caps.appcontainer && held == Confinement::Full {
        s.push_str(
            " No server outside the sandbox can be reached on 127.0.0.1, also with the network. node \
             needs --preserve-symlinks and --preserve-symlinks-main to begin with a script, and does not \
             hear from programs that it starts, so npm scripts and test runners can hang. Python's \
             multiprocessing fails. Leave these to the user.",
        );
    }
    if let Some(extra) = profile
        .instructions
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        s.push_str("\n\n");
        s.push_str(extra.trim());
    }
    s
}

impl Session {
    /// Resolves the profile, provider, key and model, then the sandbox,
    /// MCP servers and audit log. `Err(None)`: the window closed.
    async fn begin(
        launch: &Launch,
        shared: &Shared,
        rx: &mut mpsc::UnboundedReceiver<Input>,
    ) -> Result<Self, Option<String>> {
        let agents = &launch.agents;
        let profile = match agents.profiles.get(&launch.profile) {
            Some(p) => p.clone(),
            None if launch.profile == "default" => ProfileConfig::default(),
            None => {
                return Err(Some(format!(
                    "no agent profile named {} in [agents.profiles]",
                    launch.profile
                )));
            }
        };
        let resumed = match &launch.resume {
            Some(id) if agents.history => Some(
                Saved::load(&history::dir(&launch.paths.state_dir), id)
                    .map_err(|e| Some(format!("cannot resume {id}: {e}")))?,
            ),
            Some(_) => {
                return Err(Some(
                    "conversations are not kept ([agents] history = false)".into(),
                ));
            }
            None => None,
        };
        if agents.providers.is_empty() {
            return Err(Some(
                "no providers are configured: add one under [agents.providers.<name>] in config.toml \
                 (see docs/agents.md), store its key with `termos secret set <name>`, and open the agent again"
                    .into(),
            ));
        }
        // The provider.
        let chosen = launch.provider.as_ref().or(profile.provider.as_ref());
        let provider_name = match (&resumed, chosen) {
            (Some(s), _) => s.provider.clone(),
            (None, Some(p)) => p.clone(),
            (None, None) if agents.providers.len() == 1 => {
                agents.providers.keys().next().cloned().unwrap_or_default()
            }
            (None, None) => {
                let names: Vec<String> = agents.providers.keys().cloned().collect();
                if launch.headless.is_on() {
                    return Err(Some(format!(
                        "pick a provider with --provider ({}), or set `provider` in the profile",
                        names.join(", ")
                    )));
                }
                shared.phase(
                    Phase::PickProvider {
                        names: names.clone(),
                    },
                    "pick a provider",
                );
                wait_for(rx, |i| match i {
                    Input::Provider(p) if names.contains(&p) => Some(p),
                    _ => None,
                })
                .await
                .ok_or(None)?
            }
        };
        let Some(pcfg) = agents.providers.get(&provider_name).cloned() else {
            return Err(Some(format!(
                "no provider named {provider_name} in [agents.providers]"
            )));
        };
        shared.update(|v| {
            v.provider.clone_from(&provider_name);
            v.status = "reading the API key…".into();
        });
        // Keys: the provider's and the MCP servers'.
        let store = launch.secrets.clone();
        let mut redactor = Redactor::new();
        let key = match &pcfg.key {
            Some(r) => {
                let headless = launch.headless.is_on();
                let k = read_secret(&store, r.name(), headless, None, shared, rx).await?;
                redactor.add(&k);
                Some(k)
            }
            None => None,
        };
        let before = servers::prepare(launch, &profile, &mut redactor, shared, rx).await?;
        // A `local` provider without an address uses the model router.
        let provider_cfg = pcfg.clone();
        let mut pcfg = pcfg;
        let mut key = key;
        let mut routed = None;
        if provider::uses_router(&pcfg) {
            shared.update(|v| v.status = "finding the local model router…".into());
            let (url, token) = provider::local::router(
                &launch.paths,
                launch.helper.as_deref(),
                launch.config_file.as_deref(),
            )
            .await
            .map_err(|e| Some(e.message))?;
            redactor.add(&token);
            routed = Some((url.clone(), token.clone()));
            pcfg.base_url = Some(url);
            key = Some(token);
        }
        let provider = provider::build(&provider_name, &pcfg, key).map_err(|e| Some(e.message))?;
        // The model.
        let chosen = launch
            .model
            .as_deref()
            .or(profile.model.as_deref())
            .filter(|m| !m.is_empty());
        let (model, listed) = match (&resumed, chosen) {
            (Some(s), _) => (s.model.clone(), None),
            (None, Some(m)) => (m.to_owned(), None),
            (None, None) if launch.headless.is_on() => {
                let listed = match provider.list_models().await {
                    Ok(m) if !m.is_empty() => {
                        let ids: Vec<&str> = m.iter().take(12).map(|m| m.id.as_str()).collect();
                        format!(
                            "; {provider_name} lists {}{}",
                            ids.join(", "),
                            if m.len() > ids.len() { ", …" } else { "" }
                        )
                    }
                    _ => String::new(),
                };
                return Err(Some(format!(
                    "pick a model with --model, or set `model` in the profile{listed}"
                )));
            }
            (None, None) => {
                shared.phase(Phase::Starting, "listing models…");
                let (models, error) = match provider.list_models().await {
                    Ok(m) if m.is_empty() => (
                        Vec::new(),
                        Some("the provider lists no models: type one".to_owned()),
                    ),
                    Ok(m) => (m, None),
                    Err(e) => {
                        let why = e.while_listing(&provider_name, &provider_cfg);
                        (
                            Vec::new(),
                            Some(format!("{why} You can type a model's id.")),
                        )
                    }
                };
                shared.phase(
                    Phase::PickModel {
                        models: models.clone(),
                        error,
                    },
                    "pick a model",
                );
                let model = wait_for(rx, |i| match i {
                    Input::Model(m) if !m.trim().is_empty() => Some(m.trim().to_owned()),
                    _ => None,
                })
                .await
                .ok_or(None)?;
                let info = models.into_iter().find(|m| m.id == model);
                (model, info)
            }
        };
        let price = provider::price_for(&pcfg, &model, listed.as_ref());
        // A model of this machine may not be up to the work.
        let note = match &routed {
            Some((url, token)) => provider::local::note(url, token, &model).await,
            None => None,
        };
        let listed_before = resumed.is_none() && chosen.is_none();
        // Sandbox, policy, tools.
        let caps = sandbox::probe(launch.helper.as_deref()).clone();
        let confinement = caps.confinement(profile.sandbox);
        let secrets_file = crate::secrets::file_path(&launch.paths.data_dir);
        let mut policy = Policy::new(
            &launch.profile,
            &profile,
            &launch.workspace,
            launch.home.as_deref(),
            vec![secrets_file],
            confinement,
        );
        let hidden = sandbox::hidden(
            &launch.paths,
            launch.home.as_deref(),
            launch.record_dir.as_deref(),
        );
        let setup = SandboxSetup {
            caps: caps.clone(),
            helper: launch.helper.clone(),
            hidden,
        };
        let sandbox_line = caps.describe(profile.sandbox);
        let hub = if profile.mcp_servers.is_empty() || launch.headless.is_on() {
            mcp::Hub::default()
        } else {
            shared.phase(Phase::Starting, "starting MCP servers…");
            let mut names = profile.mcp_servers.clone();
            names.retain(|n| !before.left_out.contains(n));
            mcp::Hub::start(
                &names,
                &agents.mcp,
                &before.keys,
                &mcp::Launch {
                    caps: &caps,
                    mode: profile.sandbox,
                    helper: launch.helper.as_deref(),
                    workspace: &policy.workspace,
                    hidden: &setup.hidden,
                    asks: before.asks.clone(),
                    sign_ins: before.sign_ins(),
                },
            )
            .await
        };
        for p in &hub.problems {
            shared.error(p.clone());
        }
        let workspace = policy.workspace.clone();
        let mut system = system_prompt(&workspace, &caps, &profile);
        match &launch.headless {
            Headless::Off => {}
            Headless::ReadOnly => system.push_str(HEADLESS_NOTE),
            Headless::Edits { commands } => {
                system.push_str(UNATTENDED_NOTE);
                if commands.is_empty() {
                    system.push_str(" You may run no commands.");
                } else {
                    system.push_str(" The commands you may run: ");
                    system.push_str(&commands.join(", "));
                    system.push('.');
                }
            }
        }
        let mut from_project = project::FromProject::settle(launch, shared, rx).await?;
        policy.read_paths.extend(from_project.files());
        let known = provider.window(&model);
        let known = known.or(resumed.as_ref().and_then(|s| s.window));
        let skills = Skills::new(std::mem::take(&mut from_project.skills), known);
        let mut tools = Toolbox {
            policy,
            sandbox: setup,
            redactor,
            mcp: hub,
            headless: launch.headless.clone(),
            logs: Some(RunLogs::new(&launch.paths.state_dir)),
            skills,
            breaks_marks: provider::reads_marks(&provider_cfg),
        };
        let specs = tools.specs();
        let tools_hash = provider::tools_hash(&specs);
        // The session's identity, audit log and history.
        let Saved {
            id,
            messages,
            usage,
            created,
            updated,
            shortened,
            summaries,
            mut thinking_from,
            window: saved_window,
            system: began_with,
            tools_hash: had_tools,
            length,
            rules: rules_told,
            ..
        } = resumed.unwrap_or_else(|| {
            let now = jiff::Timestamp::now().to_string();
            Saved {
                id: history::new_id(),
                created: now.clone(),
                updated: now,
                ..Saved::default()
            }
        });
        tools.skills_loaded_in(&messages);
        let mut new_system = None;
        match (began_with, had_tools) {
            // What the model has thought and what the provider has cached hold
            // for these words only. What changed is said at the end.
            (Some(was), Some(had)) if had == tools_hash => {
                new_system = Some(std::mem::replace(&mut system, was));
            }
            // Its thinking was about other tools.
            (_, Some(_)) => thinking_from = messages.len(),
            // Of a TermOS that did not keep them.
            (_, None) => {}
        }
        let mut audit = match AuditLog::open(&audit::dir(&launch.paths.state_dir), &id) {
            Ok(a) => Some(a),
            Err(e) => {
                shared.error(format!(
                    "no audit log ({e}): tools will not run without one"
                ));
                None
            }
        };
        if let Some(a) = &mut audit {
            let _ = a.append(Event::Session {
                profile: launch.profile.clone(),
                provider: provider_name.clone(),
                model: model.clone(),
                workspace: workspace.display().to_string(),
                sandbox: sandbox_line.clone(),
            });
        }
        if let Some(j) = &launch.journal {
            j.record(journal::Event::Session {
                session: id.clone(),
                profile: launch.profile.clone(),
                provider: provider_name.clone(),
                model: model.clone(),
                state: "started".into(),
            });
        }
        let history_dir = agents
            .history
            .then(|| history::dir(&launch.paths.state_dir));
        let cost = price.map(|p| usage.cost(&p));
        let window = provider.window(&model).or(saved_window);
        let kept = Kept {
            shortened,
            summaries,
            thinking_from,
            length,
        };
        let talk = Talk::new(
            provider.kind(),
            provider.takes_back(),
            fixed_size(&system, &specs),
            messages,
            kept,
        );
        shared.update(|v| {
            v.model.clone_from(&model);
            v.window = window;
            v.used = talk.kept().length.map(|_| talk.length());
            v.sandbox.clone_from(&sandbox_line);
            v.confinement = confinement;
            v.session_id.clone_from(&id);
            v.usage = usage;
            v.cost = cost;
            v.workspace.clone_from(&workspace);
            push_items(v, &talk);
            if !talk.messages.is_empty() {
                v.items.push(Item::Notice("resumed".into()));
            }
            v.items.extend(note.map(Item::Notice));
        });
        let ask_for_list = !listed_before && provider.window(&model).is_none();
        let list_after_answer = provider::uses_router(&provider_cfg);
        let mut session = Self {
            shared: shared.clone(),
            id,
            provider,
            provider_name,
            provider_cfg,
            model,
            price,
            listed_price: Arc::default(),
            saved_window,
            less_than: None,
            listing: JoinSet::new(),
            list_after_answer,
            system,
            new_system,
            tools,
            servers: before.servers,
            tools_hash,
            project: Some(from_project),
            rules_told,
            approvals: SessionApprovals::default(),
            talk,
            tight: false,
            last_read: None,
            told: Told::default(),
            summaries: agents.summaries,
            no_notes: false,
            said_no: None,
            usage,
            audit,
            history_dir,
            created,
            updated,
            spoken: false,
            profile: launch.profile.clone(),
            workspace,
            journal: launch.journal.clone(),
            headless: launch.headless.is_on(),
            turns: launch.turns.clone(),
        };
        // Once: a list without the window will not have it later.
        if ask_for_list {
            session.look_up();
        }
        session.take_new_secrets();
        session.tell_signed_out();
        // An ask from a script hears it when it is refused.
        if let Some(why) = session.no_room_beside_tools().filter(|_| !session.headless) {
            shared.error(why);
        }
        Ok(session)
    }

    /// Asks in the background for the list of models, which says how much the
    /// model takes, and what it costs.
    fn look_up(&mut self) {
        let (provider, shared) = (Arc::clone(&self.provider), self.shared.clone());
        let (cfg, model) = (self.provider_cfg.clone(), self.model.clone());
        let price = Arc::clone(&self.listed_price);
        self.listing.spawn(async move {
            match provider.list_models().await {
                Ok(models) => {
                    let of_it = models.iter().find(|m| m.id == model);
                    if let Some(p) = provider::price_for(&cfg, &model, of_it) {
                        let _ = price.set(p);
                    }
                }
                Err(e) => tracing::debug!("no list of models: {:?}", e.kind),
            }
            let window = provider.window(&model);
            shared.update(|v| {
                v.window = window.or(v.window);
                v.cost = v.cost.or_else(|| Some(v.usage.cost(price.get()?)));
            });
        });
    }

    fn price(&self) -> Option<Price> {
        self.price.or_else(|| self.listed_price.get().copied())
    }

    /// How many tokens the model takes, as far as it is known.
    fn window(&self) -> Option<u32> {
        self.provider.window(&self.model).or(self.saved_window)
    }

    /// The same, or what it takes at most.
    fn at_most(&self) -> Option<u64> {
        self.window().map(u64::from).or(self.less_than)
    }

    /// Some servers leave out the beginning of a conversation that is too long,
    /// and give an answer (Ollama). Of `sent` tokens, as TermOS estimates
    /// them, this one read `read`: what the user has to know of that. Also when
    /// it read more than the model takes, as far as TermOS knows.
    /// `grown`: how many it read before, and the bytes added since.
    fn read_less(&mut self, sent: u64, read: u64, grown: Option<(u64, usize)>) -> Option<String> {
        use termos_core::config::agents::ProviderKind::{Local, OpenaiCompatible};
        // The others say no.
        if !matches!(self.provider.kind(), OpenaiCompatible | Local) || self.told.read_less {
            return None;
        }
        // No model takes less than this, and in a few words the instructions
        // weigh more than what is estimated.
        let counts = read >= 1000;
        // Text has six bytes a token at most, TermOS counts with three.
        let less = counts && read * 2 < sent;
        // More was sent than before, and it read as much.
        let stands = counts
            && grown.is_some_and(|(before, new)| new > 2000 && read < before + new as u64 / 10);
        let window = self.window().map(u64::from);
        let name = &self.provider_name;
        let said = if let Some(w) = window.filter(|w| read > *w) {
            format!(
                "{name} counted {read} tokens, more than the model is said to take ({w}). If it \
                 takes more, set `context` in [agents.providers.{name}] to that, or TermOS leaves \
                 out more than it has to. If not, it has read only a part."
            )
        } else if less || stands || window.is_some_and(|w| sent * 7 / 10 > w) {
            let then = match window {
                None => format!(
                    "Set `context` in [agents.providers.{name}] to what the model takes, and \
                     TermOS keeps conversations short enough."
                ),
                // A new conversation would have the same fault.
                Some(w) if sent <= w => format!(
                    "The model should take {w}: start the server with that much, or set `context` \
                     in [agents.providers.{name}] to what the server was started with."
                ),
                Some(_) if let Some(why) = self.no_room_beside_tools() => {
                    self.told.full = true;
                    why
                }
                Some(_) => {
                    self.told.full = true;
                    let how = if self.headless { "" } else { "send `n` to " };
                    format!("Nothing more can be left out: {how}start a new one.")
                }
            };
            format!(
                "{name} seems to have read only the end of the conversation, which is about \
                 {sent} tokens long. {then}"
            )
        } else {
            return None;
        };
        self.told.read_less = true;
        Some(said)
    }

    /// The provider refused the conversation for its length: makes it shorter,
    /// as far as that is possible. Whether there is something to try again.
    fn shorten_after(&mut self, e: &ProviderError, time: u32) -> bool {
        /// A model that uses tools takes this much.
        const LEAST: u64 = 4096;
        let said = e.too_long.unwrap_or_default();
        let limit = said.limit.or(self.window()).map(u64::from);
        self.talk.was_too_long(said.sent, limit);
        let long = self.talk.length();
        if limit.is_none() {
            self.less_than = Some(self.less_than.map_or(long, |l| l.min(long)));
        }
        // Most of the window is there for the answer: only that was too much.
        let tight = !self.tight && limit.is_some_and(|l| long < l);
        self.tight |= tight;
        let enough = tight && limit.is_some_and(|l| long + l / 4 <= l);
        let mut window = match limit {
            Some(l) => l,
            // Nobody says how much it takes: less than this.
            None if time == 1 => long / 2,
            None => LEAST.min(long / 2),
        };
        let fits = window - window / 10;
        if time > 1 {
            window /= 2;
        }
        let tools = &self.tools;
        let (mut cut, mut gone) = (0, 0);
        // Less each time: what the model has not read yet has to go in, too.
        for _ in 0..if enough { 0 } else { 3 } {
            cut += self
                .talk
                .cut_unread(window, &mut |tool, input, text, room| {
                    tools.fit(tool, input, text.to_owned(), room)
                });
            gone += self.talk.leave_out(if time == 1 { window / 2 } else { 0 });
            if self.talk.length() <= fits {
                break;
            }
            window /= 2;
        }
        if cut + gone == 0 && !tight {
            return false;
        }
        self.write_down();
        self.shared.notice(if gone > 0 {
            "The conversation was too long for the model. Old results of tools were left out."
        } else if cut > 0 {
            "The conversation was too long for the model. The last results of tools were cut."
        } else {
            "The conversation and the room for the answer were too long together. The answer gets \
             less room."
        });
        true
    }

    fn request(&self) -> ChatRequest {
        self.request_of(self.talk.sent(), self.talk.length())
    }

    /// One with these messages, which have `long` tokens.
    fn request_of(&self, messages: Vec<Message>, long: u64) -> ChatRequest {
        let window = self.window();
        let most = self.provider_cfg.max_tokens.map_or(REPLY, u64::from);
        let free = window.map(|w| u64::from(w).saturating_sub(long) * 3 / 4);
        ChatRequest {
            model: self.model.clone(),
            system: self.system.clone(),
            messages: Arc::new(messages),
            tools: Arc::new(self.tools.specs()),
            max_tokens: free
                .filter(|_| self.tight)
                .map(|f| f.clamp(256, most.max(256))),
            window,
            drop_thinking: self.talk.drop_thinking(),
            no_calls: false,
        }
    }

    /// After something was said.
    fn save(&mut self) {
        self.updated = jiff::Timestamp::now().to_string();
        self.spoken = true;
        self.write_down();
    }

    /// The window closes. One that was only looked at stays as it was: when
    /// it was, and whether a program had it; only where its audit log ends
    /// is new.
    fn save_closed(&self) {
        if self.spoken {
            self.write_down();
        } else if let Some(dir) = &self.history_dir
            && let Ok(mut saved) = Saved::load(dir, &self.id)
        {
            saved.audit_head = self.audit.as_ref().map(|a| a.head().to_owned());
            if let Err(e) = saved.save(dir) {
                tracing::warn!("cannot save the conversation: {e}");
            }
        }
    }

    fn write_down(&self) {
        let Some(dir) = &self.history_dir else { return };
        let kept = self.talk.kept();
        let saved = Saved {
            version: 1,
            id: self.id.clone(),
            profile: self.profile.clone(),
            provider: self.provider_name.clone(),
            model: self.model.clone(),
            workspace: self.workspace.clone(),
            created: self.created.clone(),
            updated: self.updated.clone(),
            messages: self.talk.messages.clone(),
            usage: self.usage,
            audit_head: self.audit.as_ref().map(|a| a.head().to_owned()),
            headless: self.headless,
            system: Some(self.system.clone()),
            tools_hash: Some(self.tools_hash.clone()),
            shortened: kept.shortened,
            summaries: kept.summaries,
            thinking_from: kept.thinking_from,
            window: self.window(),
            length: kept.length,
            rules: self.rules_told.clone(),
        };
        if let Err(e) = saved.save(dir) {
            tracing::warn!("cannot save the conversation: {e}");
        }
    }

    fn audit(&mut self, event: Event) {
        if let (Some(j), Event::Tool { tool, decision, .. }) = (&self.journal, &event) {
            j.record(journal::Event::Tool {
                session: self.id.clone(),
                tool: tool.clone(),
                decision: decision.clone(),
            });
        }
        if let Some(a) = &mut self.audit
            && let Err(e) = a.append(event)
        {
            tracing::warn!("cannot write the audit log: {e}");
            self.shared
                .error(format!("cannot write the audit log: {e}"));
            self.audit = None;
        }
    }

    async fn tell_turn(&self, moment: Moment) {
        let Some(hook) = self.turns.clone() else {
            return;
        };
        let turn = Turn {
            who: "termos".into(),
            account: None,
            conversation: Some(self.id.clone()),
            turn: None,
            pane: None,
            folder: self.workspace.clone(),
        };
        // It reads the project's files.
        let told = tokio::task::spawn_blocking(move || hook(&turn, moment)).await;
        if let Err(e) = told {
            tracing::warn!("a turn was not noted: {e}");
        }
    }

    /// One user message and everything it leads to.
    async fn turn(
        &mut self,
        text: String,
        rx: &mut mpsc::UnboundedReceiver<Input>,
    ) -> Result<(), Interrupt> {
        let text = self.tools.redactor.text_known(&text);
        let mut said = Vec::new();
        if self.talk.messages.is_empty() {
            // Not when the window was opened, which can be days before.
            self.created = jiff::Timestamp::now().to_string();
            self.fit_to_window().await;
        }
        said.extend(self.rules_to_tell());
        said.extend(self.changed_instructions());
        self.shared
            .update(|v| v.items.push(Item::User(text.clone())));
        said.push(Block::Text { text });
        self.talk.turn_begins(said);
        self.told.left_out = false;
        self.no_notes = false;
        self.said_no = self.said_no.map(|_| false);
        // Servers leave out the thinking of the turns before.
        self.last_read = None;
        self.save();
        self.look_at_servers(true, rx).await?;
        for _ in 0..MAX_ROUNDS {
            let reply = self.ask_model(rx).await?;
            let calls: Vec<(String, String, serde_json::Value)> = reply
                .message
                .content
                .iter()
                .filter_map(|b| match b {
                    Block::ToolUse { id, name, input } => {
                        Some((id.clone(), name.clone(), input.clone()))
                    }
                    _ => None,
                })
                .collect();
            let kept = self.talk.answered(&reply);
            self.save();
            let truncated = matches!(reply.stop, StopReason::MaxTokens);
            match &reply.stop {
                // Also in the middle of an answer, or of a call.
                StopReason::Refusal(why) => {
                    let why = why.as_ref().map(|w| format!(" ({w})"));
                    let why = why.unwrap_or_default();
                    self.shared.error(format!("the model declined{why}"));
                    return Err(Interrupt::Failed);
                }
                StopReason::MaxTokens if calls.is_empty() => {
                    self.shared.error(self.how_it_was_cut(&reply));
                    return Err(Interrupt::CutOff);
                }
                StopReason::MaxTokens => self.shared.notice("the reply hit its token limit"),
                _ if !kept => self.shared.notice("the model gave an empty answer"),
                StopReason::Other(o) => tracing::debug!("stop reason {o}"),
                StopReason::EndTurn | StopReason::ToolUse => {}
            }
            if calls.is_empty() {
                return Ok(());
            }
            let mut results = Vec::new();
            let mut interrupted = None;
            let mut share = self.talk.share(self.at_most());
            let many = calls.len();
            for (n, (id, name, input)) in calls.into_iter().enumerate() {
                if interrupted.is_some() {
                    results.push(tool_result(
                        &id,
                        Output {
                            text: "cancelled by the user".into(),
                            is_error: true,
                        },
                    ));
                    continue;
                }
                let bad = reply
                    .bad_inputs
                    .iter()
                    .find(|(b, _)| *b == id)
                    .map(|(_, e)| e.clone());
                let out = if let Some(e) = bad {
                    let why = if truncated {
                        "the reply was cut off by its token limit"
                    } else {
                        "it was not valid JSON"
                    };
                    self.record_refused(&id, &name, &input, "invalid", why);
                    Output {
                        text: format!("the tool input could not be used: {why} ({e})"),
                        is_error: true,
                    }
                } else {
                    let room = share.next(many - n);
                    match self.call_tool(&id, &name, &input, room, rx).await {
                        Ok(out) => out,
                        Err(i) => {
                            interrupted = Some(i);
                            Output {
                                text: "cancelled by the user".into(),
                                is_error: true,
                            }
                        }
                    }
                };
                share.took(out.text.len());
                results.push(tool_result(&id, out));
            }
            self.talk.messages.push(Message {
                role: Role::User,
                content: results,
            });
            self.save();
            if let Some(i) = interrupted {
                return Err(i);
            }
        }
        self.shared.notice(format!(
            "stopped after {MAX_ROUNDS} rounds of tool calls: send a message to continue"
        ));
        Ok(())
    }

    /// The instructions of now, when the model knows others: those the
    /// conversation began with, which are still sent, or what was said here
    /// later. It is said in the next message, once.
    fn changed_instructions(&mut self) -> Option<Block> {
        let now = self.new_system.take()?;
        let text = format!(
            "TermOS's instructions have changed since this conversation began. These replace \
             them:\n\n{now}"
        );
        let told = self.talk.messages.iter().rev().flat_map(|m| &m.content);
        let mut told = told.filter_map(|b| match b {
            Block::Context { name, text } if name == NEW_INSTRUCTIONS => Some(text),
            _ => None,
        });
        let known = match told.next() {
            Some(last) => *last == text,
            None => now == self.system,
        };
        if known {
            return None;
        }
        self.shared.notice(context_line(NEW_INSTRUCTIONS, &text));
        Some(Block::Context {
            name: NEW_INSTRUCTIONS.into(),
            text,
        })
    }

    fn how_it_was_cut(&self, reply: &Reply) -> String {
        let long = reply.usage.total();
        let why = match self.window().map(u64::from) {
            Some(w) if long * 100 >= w * 97 => "the conversation fills all that the model takes",
            Some(_) => {
                "it reached the most tokens that a reply may have (`max-tokens` in the provider's table)"
            }
            None => {
                "it reached the most tokens that a reply may have (`max-tokens` in the provider's \
                 table), or all that the model takes"
            }
        };
        let then = if self.headless {
            ""
        } else {
            " Send a message to go on."
        };
        format!("The answer is cut off: {why}.{then}")
    }

    /// What a request has used, for all who want to know.
    fn count(&mut self, u: Usage) {
        self.usage.add(u);
        if let Some(j) = &self.journal {
            j.record(journal::Event::Usage {
                session: self.id.clone(),
                provider: self.provider_name.clone(),
                model: self.model.clone(),
                input: u.input,
                output: u.output,
                cache_read: u.cache_read,
                cache_write: u.cache_write,
                cost: self.price().map(|p| u.cost(&p)),
            });
        }
        let (usage, cost) = (self.usage, self.price().map(|p| self.usage.cost(&p)));
        self.shared.update(|v| (v.usage, v.cost) = (usage, cost));
    }

    /// Streams the model's reply, retrying what can be retried.
    async fn ask_model(
        &mut self,
        rx: &mut mpsc::UnboundedReceiver<Input>,
    ) -> Result<Reply, Interrupt> {
        self.make_room(rx).await?;
        let mut req = self.request();
        let mut sent = self.talk.length_of_plain_text();
        let new = self.talk.new_bytes();
        let mut grown = self.last_read.take().map(|before| (before, new));
        let mut wait = Duration::from_secs(2);
        let mut tries = 0;
        // How often it was changed, for its length and for its thinking.
        let (mut shorter, mut rethought) = (0, 0);
        loop {
            tries += 1;
            self.shared.update(|v| v.status = "thinking…".into());
            let shared = self.shared.clone();
            let mut streamed = false;
            let mut on_delta = |d: Delta| {
                streamed = true;
                shared.update(|v| match d {
                    Delta::Text(t) => v.streaming_text(false).push_str(&t),
                    Delta::Thinking(t) => v.streaming_text(true).push_str(&t),
                    Delta::ToolStart { name } => {
                        v.close_streams();
                        v.status = format!("preparing {name}…");
                    }
                });
            };
            let result = tokio::select! {
                r = self.provider.chat(&req, &mut on_delta) => r,
                i = next_interrupt(rx) => {
                    self.shared.update(View::close_streams);
                    return Err(i);
                }
            };
            self.shared.update(View::close_streams);
            match result {
                Ok(reply) => {
                    self.count(reply.usage);
                    // Not every server counts.
                    let used = Some(reply.usage.total()).filter(|t| *t > 0);
                    // The server was started again with more room.
                    let beyond = |w: &u32| used.is_some_and(|u| u > u64::from(*w));
                    self.saved_window = self.saved_window.filter(|w| !beyond(w));
                    self.less_than = self.less_than.filter(|l| used.is_none_or(|u| u < *l));
                    let window = self.window();
                    self.shared.update(|v| {
                        v.used = used.or(v.used);
                        v.window = window;
                    });
                    if std::mem::take(&mut self.list_after_answer) {
                        self.look_up();
                    }
                    let read = reply.usage.input + reply.usage.cache_read + reply.usage.cache_write;
                    if let Some(notice) = self.read_less(sent, read, grown) {
                        self.shared.notice(notice);
                    }
                    let full = self.told.full;
                    self.shared
                        .update(|v| (v.full, v.takes_back) = (full, false));
                    self.last_read = Some(read);
                    if let Some(c) = reply.cleared
                        && !std::mem::replace(&mut self.told.cleared, true)
                    {
                        self.shared.notice(format!(
                            "The conversation is long: {} leaves out its oldest results of tools \
                             (now {}, {} tokens).",
                            self.provider_name, c.results, c.tokens
                        ));
                    }
                    return Ok(reply);
                }
                Err(e) => {
                    let again = !streamed
                        && match e.kind {
                            // If it can leave out something itself, that is
                            // better, and had to wait until the window was
                            // known.
                            ErrorKind::TooLong
                                if req.window.is_none()
                                    && self.window().is_some()
                                    && self.provider.clears() != Some(false) =>
                            {
                                true
                            }
                            ErrorKind::TooLong => {
                                shorter += 1;
                                shorter <= SHORTER && self.shorten_after(&e, shorter)
                                    || self.summarise(true, rx).await?
                            }
                            ErrorKind::Request
                                if rethought < 2
                                    && (req.drop_thinking || e.thinking_is_bound()) =>
                            {
                                rethought += 1;
                                tracing::info!("thinking is left out: {e}");
                                if req.drop_thinking {
                                    self.talk.leave_out_thinking()
                                } else {
                                    self.talk.thinking_is_stale();
                                    true
                                }
                            }
                            _ => false,
                        };
                    if again {
                        req = self.request();
                        (sent, grown) = (self.talk.length_of_plain_text(), None);
                        (tries, wait) = (0, Duration::from_secs(2));
                        continue;
                    }
                    if !streamed
                        && tries < TRIES
                        && let Some(pause) = e.wait(wait)
                    {
                        self.retry_pause(&e, pause, rx).await?;
                        wait *= 2;
                        continue;
                    }
                    let (sent, window) = (e.too_long.and_then(|t| t.sent), self.window());
                    let too_long = e.kind == ErrorKind::TooLong;
                    let full = too_long && !streamed;
                    let takes_back = full && !self.headless && self.talk.takes_back();
                    self.shared.update(|v| {
                        v.used = sent.or(v.used);
                        v.window = window;
                        (v.full, v.takes_back) = (full, takes_back);
                    });
                    let (name, cfg) = (&self.provider_name, &self.provider_cfg);
                    let crowded = self.no_room_beside_tools().filter(|_| full);
                    self.shared.error(if let Some(why) = crowded {
                        let back = "`u` takes your last message back.";
                        let back = if takes_back { back } else { "" };
                        format!("{why} {back}").trim_end().to_owned()
                    } else if too_long && streamed {
                        // The next one is made shorter first.
                        format!("The answer broke off: the conversation got too long ({e}).")
                    } else if self.headless {
                        e.for_asker(name, cfg)
                    } else if takes_back {
                        let said = e.for_user(name, cfg);
                        format!("{said} Or send `u` to take your last message back.")
                    } else {
                        e.for_user(name, cfg)
                    });
                    return Err(Interrupt::Failed);
                }
            }
        }
    }

    /// Takes back what the user said last, when it has no answer: it was too
    /// long, and nothing after it could be answered either. The window has the
    /// text.
    fn take_back(&mut self) {
        if !self.talk.take_back() {
            return;
        }
        self.write_down();
        let more = self.talk.takes_back();
        let used = self.talk.length();
        self.shared.update(|v| {
            let last = v.items.iter().rposition(|i| matches!(i, Item::User(_)));
            let since = v.items.split_off(last.unwrap_or(v.items.len()));
            // What stands for the older part does so still.
            let stays = since.into_iter().filter(|i| matches!(i, Item::Summary(_)));
            v.items.extend(stays);
            (v.full, v.takes_back, v.failed) = (more, more, None);
            v.used = v.used.map(|_| used);
        });
    }

    async fn retry_pause(
        &self,
        e: &ProviderError,
        wait: Duration,
        rx: &mut mpsc::UnboundedReceiver<Input>,
    ) -> Result<(), Interrupt> {
        self.shared.update(|v| {
            // The server's words can be longer than the line.
            v.status = format!("trying again in {:.0} s: {e}", wait.as_secs_f64().ceil())
        });
        tokio::select! {
            () = tokio::time::sleep(wait) => Ok(()),
            i = next_interrupt(rx) => Err(i),
        }
    }

    fn record_refused(
        &mut self,
        id: &str,
        tool: &str,
        input: &serde_json::Value,
        decision: &str,
        why: &str,
    ) {
        let args = self.tools.redactor.value(input);
        self.audit(Event::Tool {
            id: id.to_owned(),
            tool: tool.to_owned(),
            args,
            decision: decision.to_owned(),
            reason: why.to_owned(),
            result: None,
            ok: None,
        });
        let (id, tool, why) = (id.to_owned(), tool.to_owned(), why.to_owned());
        self.shared.update(|v| {
            v.items.push(Item::Tool(Box::new(ToolItem {
                id,
                tool: tool.clone(),
                summary: tool,
                state: ToolState::Denied(why),
                result: None,
                term: None,
            })));
        });
    }

    /// Prepares, decides, asks, runs and records one call.
    async fn call_tool(
        &mut self,
        id: &str,
        name: &str,
        input: &serde_json::Value,
        room: usize,
        rx: &mut mpsc::UnboundedReceiver<Input>,
    ) -> Result<Output, Interrupt> {
        let call = match self.tools.prepare(id, name, input) {
            Ok(c) => c,
            Err(e) => {
                self.record_refused(id, name, input, "invalid", &e);
                return Ok(Output {
                    text: e,
                    is_error: true,
                });
            }
        };
        let summary = summarize(&call, &self.tools);
        self.shared.update(|v| {
            v.items.push(Item::Tool(Box::new(ToolItem {
                id: id.to_owned(),
                tool: name.to_owned(),
                summary: summary.clone(),
                state: ToolState::Asking,
                result: None,
                term: None,
            })));
        });
        if self.audit.is_none() {
            let why = "TermOS cannot write the audit log, so no tool runs";
            self.set_tool_state(id, ToolState::Denied(why.into()));
            return Ok(Output {
                text: why.into(),
                is_error: true,
            });
        }
        let (decision, reason) = match self.tools.decide(&call, &self.approvals) {
            Decision::Allow(why) => ("allowed", why),
            Decision::Deny(why) => {
                self.finish_call(&call, "denied", &why, None);
                self.set_tool_state(id, ToolState::Denied(why.clone()));
                return Ok(Output {
                    text: format!("refused by the permission profile: {why}"),
                    is_error: true,
                });
            }
            Decision::Ask { why, remember } => {
                let question = question(&call, &self.tools, &why);
                let asked = question.id();
                let pending = Pending {
                    call_id: id.to_owned(),
                    question,
                    tool: name.to_owned(),
                    summary: summary.clone(),
                    why: why.clone(),
                    remember,
                    preview: call.preview.clone(),
                };
                self.shared
                    .phase(Phase::Confirm(Box::new(pending)), "waiting for your answer");
                let answer = loop {
                    match rx.recv().await {
                        Some(Input::Approve {
                            question,
                            remember: r,
                        }) if question == asked => break Some(r && remember),
                        Some(Input::Deny { question }) if question == asked => break None,
                        Some(Input::Cancel) => {
                            self.finish_call(&call, "cancelled", "the user cancelled", None);
                            self.set_tool_state(id, ToolState::Cancelled);
                            self.shared.phase(Phase::Busy, "");
                            return Err(Interrupt::Cancelled);
                        }
                        Some(Input::Close) | None => return Err(Interrupt::Closed),
                        Some(_) => {}
                    }
                };
                self.shared.phase(Phase::Busy, "");
                match answer {
                    Some(remember) => {
                        if remember {
                            for a in &call.actions {
                                self.approvals.approve(a);
                            }
                        }
                        (
                            "approved",
                            if remember {
                                format!("{why}; approved for this session")
                            } else {
                                why
                            },
                        )
                    }
                    None => {
                        self.finish_call(&call, "refused", "the user refused", None);
                        self.set_tool_state(id, ToolState::Denied("you refused".into()));
                        return Ok(Output {
                            text: room::REFUSED.into(),
                            is_error: true,
                        });
                    }
                }
            }
        };
        self.set_tool_state(id, ToolState::Running);
        self.shared
            .update(|v| v.status = format!("running {name}…"));
        let shared = self.shared.clone();
        let tid = id.to_owned();
        let mut on_output = |bytes: &[u8]| {
            shared.update(|v| {
                if let Some(t) = v.tool_mut(&tid) {
                    let term = t
                        .term
                        .get_or_insert_with(|| AlacrittyVt::new(TERM_COLS, TERM_ROWS, 2000));
                    term.advance(bytes);
                }
            });
        };
        let out = match self.run_and_ask(&call, room, &mut on_output, rx).await {
            Ok(out) => out,
            Err(i) => {
                self.finish_call(
                    &call,
                    decision,
                    &reason,
                    Some(&Output {
                        text: "cancelled by the user".into(),
                        is_error: true,
                    }),
                );
                self.set_tool_state(id, ToolState::Cancelled);
                return Err(i);
            }
        };
        if call.is_of_a_server() {
            self.tell_signed_out();
        }
        let out = Output {
            text: self.tools.redactor.text(&out.text),
            is_error: out.is_error,
        };
        self.finish_call(&call, decision, &reason, Some(&out));
        if name == "skill" && !out.is_error {
            self.tools
                .skill_loaded(input["name"].as_str().unwrap_or_default());
        }
        let first_lines: String = out.text.lines().take(6).collect::<Vec<_>>().join("\n");
        let state = if out.is_error {
            ToolState::Failed
        } else {
            ToolState::Done
        };
        self.shared.update(|v| {
            if let Some(t) = v.tool_mut(id) {
                t.state = state;
                if t.term.is_none() {
                    t.result = Some(first_lines);
                } else {
                    t.result = out.text.lines().next().map(str::to_owned);
                }
            }
        });
        Ok(out)
    }

    fn set_tool_state(&self, id: &str, state: ToolState) {
        self.shared.update(|v| {
            if let Some(t) = v.tool_mut(id) {
                t.state = state;
            }
        });
    }

    fn finish_call(&mut self, call: &Call, decision: &str, reason: &str, out: Option<&Output>) {
        let args = self.tools.redactor.value(&call.args);
        let result = out.map(|o| {
            let first: String = o.text.lines().take(3).collect::<Vec<_>>().join(" | ");
            let first: String = first.chars().take(300).collect();
            self.tools.redactor.text(&first)
        });
        self.audit(Event::Tool {
            id: call.id.clone(),
            tool: call.tool.clone(),
            args,
            decision: decision.to_owned(),
            reason: reason.to_owned(),
            result,
            ok: out.map(|o| !o.is_error),
        });
    }

    async fn end(mut self) {
        self.audit(Event::Note {
            text: "the session window closed".into(),
        });
        if let Some(j) = &self.journal {
            j.record(journal::Event::Session {
                session: self.id.clone(),
                profile: self.profile.clone(),
                provider: self.provider_name.clone(),
                model: self.model.clone(),
                state: "ended".into(),
            });
        }
        self.save_closed();
        let hub = std::mem::take(&mut self.tools.mcp);
        hub.shutdown().await;
    }
}

/// Waits for Cancel or Close (other input is ignored while busy).
async fn next_interrupt(rx: &mut mpsc::UnboundedReceiver<Input>) -> Interrupt {
    loop {
        match rx.recv().await {
            Some(Input::Cancel) => return Interrupt::Cancelled,
            Some(Input::Close) | None => return Interrupt::Closed,
            Some(_) => {}
        }
    }
}

/// Reads a secret, asking for the secrets file's passphrase while it is
/// locked (`headless`: saying so instead). `server`: the MCP server it is for,
/// and nothing else.
async fn read_secret(
    slot: &Arc<SecretSlot>,
    name: &str,
    headless: bool,
    server: Option<&str>,
    shared: &Shared,
    rx: &mut mpsc::UnboundedReceiver<Input>,
) -> Result<SecretString, Unread> {
    let mut error = None;
    loop {
        let (slot2, name2) = (Arc::clone(slot), name.to_owned());
        // Keyring calls may block on D-Bus.
        let got = tokio::task::spawn_blocking(move || slot2.get().get(&name2))
            .await
            .map_err(|e| Unread::Why(e.to_string()))?;
        match got {
            Ok(k) => return Ok(k),
            Err(SecretError::Locked) if headless => {
                return Err(Unread::Why(
                    "the secrets file is locked, and a headless ask cannot ask for its passphrase: \
                     use a profile whose provider needs no key (a local model), or keep the key \
                     in the OS keyring ([secrets] store = \"keyring\")"
                        .into(),
                ));
            }
            Err(SecretError::Locked) => {
                shared.phase(
                    Phase::NeedPassphrase {
                        server: server.map(str::to_owned),
                        error: error.take(),
                    },
                    "the secrets file is locked",
                );
                let pass = wait_for(rx, |i| match i {
                    Input::Passphrase(p) => Some(Some(p)),
                    Input::WithoutServer if server.is_some() => Some(None),
                    _ => None,
                })
                .await
                .ok_or(Unread::Closed)?
                .ok_or(Unread::LeftOut)?;
                shared.phase(Phase::Starting, "unlocking…");
                let slot2 = Arc::clone(slot);
                let unlocked = tokio::task::spawn_blocking(move || slot2.get().unlock(pass))
                    .await
                    .map_err(|e| Unread::Why(e.to_string()))?;
                if let Err(e) = unlocked {
                    error = Some(e.to_string());
                }
            }
            Err(e) => return Err(Unread::Why(e.to_string())),
        }
    }
}

/// Why a secret was not read.
enum Unread {
    /// The window was closed.
    Closed,
    /// The user goes on without the server it is for.
    LeftOut,
    Why(String),
}

impl From<Unread> for Option<String> {
    fn from(e: Unread) -> Self {
        match e {
            Unread::Closed => None,
            Unread::LeftOut => Some("the secrets file is locked".into()),
            Unread::Why(why) => Some(why),
        }
    }
}

fn tool_result(id: &str, out: Output) -> Block {
    Block::ToolResult {
        tool_use_id: id.to_owned(),
        content: out.text,
        is_error: out.is_error,
    }
}

/// What a call asks the user, for the list of agents: all there is to know
/// of it. [`Question`] masks it, and has to see what that hides: here only
/// the secrets go that TermOS itself keeps.
pub(crate) fn question(call: &Call, tools: &Toolbox, why: &str) -> Question {
    let known = |text: &str| tools.redactor.text_known(text);
    let text = match &call.preview {
        Preview::Command { line, network } => known(&command_line(line, *network)),
        _ => summarize(call, tools),
    };
    let q = Question::new(Asks::Permission, &text)
        .with("why", why)
        .answerable(None);
    match &call.preview {
        Preview::Diff { diff, .. } => q.with("change", &known(diff)),
        Preview::Mcp { args, .. } => q.with("arguments", args),
        // The text has all of it.
        Preview::Command { .. } | Preview::Fetch { .. } | Preview::None => q,
    }
}

fn command_line(line: &str, network: bool) -> String {
    format!("$ {line}{}", if network { "  (network)" } else { "" })
}

/// One line about a call, for the transcript and the confirmation.
fn summarize(call: &Call, tools: &Toolbox) -> String {
    let arg = |k: &str| {
        call.args
            .get(k)
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
    };
    let show = |k: &str| {
        let a = arg(k);
        if a.is_empty() {
            ".".to_owned()
        } else {
            tools.show(&tools.policy.resolve(a))
        }
    };
    match call.tool.as_str() {
        "read_file" => format!("read {}", show("path")),
        "list_dir" => format!("list {}", show("path")),
        "read_output" => match arg("search") {
            "" => format!("read the output of run {}", arg("run")),
            text => format!("search {text:?} in the output of run {}", arg("run")),
        },
        "search_code" => format!("search {:?} in {}", arg("pattern"), show("path")),
        "write_file" => format!("write {}", show("path")),
        "edit_file" => format!("edit {}", show("path")),
        "run_command" => {
            let net = call
                .args
                .get("network")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            command_line(&tools.redactor.text(arg("command")), net)
        }
        "fetch_url" => format!("fetch {}", arg("url")),
        "skill" => format!("load the skill {}", arg("name")),
        other => match &call.preview {
            Preview::Mcp { server, tool, .. } => format!("MCP {server}: {tool}"),
            _ => other.to_owned(),
        },
    }
}

/// The bytes that go with every request: the system prompt and the tools.
fn fixed_size(system: &str, tools: &[provider::ToolSpec]) -> usize {
    system.len() + serde_json::to_string(tools).map_or(0, |s| s.len())
}

/// What stands in the window for a [`Block::Context`].
fn context_line(name: &str, text: &str) -> String {
    format!("{name} ({})", human_bytes(text.len() as u64))
}

/// The transcript of a stored conversation, each summary where it was made.
fn push_items(v: &mut View, talk: &Talk) {
    let summaries = |v: &mut View, at: usize| {
        let here = talk.summaries().iter().filter(|s| s.made == at);
        let written = here.filter(|s| !s.text.is_empty());
        v.items
            .extend(written.map(|s| Item::Summary(s.text.clone())));
    };
    for (i, m) in talk.messages.iter().enumerate() {
        summaries(v, i);
        push_message_items(v, m, talk.messages.get(i + 1));
    }
    summaries(v, talk.messages.len());
}

/// Transcript items for a stored message (when resuming) and the `next` one,
/// which has the results of its calls.
fn push_message_items(v: &mut View, m: &Message, next: Option<&Message>) {
    let stopped = room::unanswered(m, next.map_or(&[], |n| &n.content));
    for b in &m.content {
        match (m.role, b) {
            (Role::User, Block::Text { text }) => v.items.push(Item::User(text.clone())),
            (_, Block::Context { name, text }) => {
                v.items.push(Item::Notice(context_line(name, text)));
            }
            (Role::Assistant, Block::Text { text }) => v.items.push(Item::Assistant {
                text: text.clone(),
                done: true,
            }),
            (Role::Assistant, Block::ToolUse { id, name, .. }) => {
                v.items.push(Item::Tool(Box::new(ToolItem {
                    id: id.clone(),
                    tool: name.clone(),
                    summary: name.clone(),
                    state: if stopped.contains(&id.as_str()) {
                        ToolState::Cancelled
                    } else {
                        ToolState::Done
                    },
                    result: None,
                    term: None,
                })))
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use termos_core::config::agents::SandboxMode;

    /// perf says that a setting of the kernel keeps it from working, which an
    /// agent would then ask to change.
    #[test]
    fn the_agent_is_told_what_the_sandbox_does_not_run() {
        use crate::sandbox::{Capabilities, Landlock};
        let said = |caps: &Capabilities, sandbox| {
            let profile = ProfileConfig {
                sandbox,
                ..ProfileConfig::default()
            };
            system_prompt(std::path::Path::new("/ws"), caps, &profile)
        };
        let none = Capabilities::none();
        let bubblewrap = Capabilities {
            bwrap: Some("/usr/bin/bwrap".into()),
            ..none.clone()
        };
        let settings = "do not change system settings";
        let auto = said(&bubblewrap, SandboxMode::Auto);
        assert_eq!(auto.contains(settings), cfg!(target_os = "linux"));
        assert!(auto.contains("/tmp is private") && !auto.contains("$TMPDIR"));
        let landlock = Capabilities {
            landlock: Landlock::Full,
            ..none.clone()
        };
        let part = said(&landlock, SandboxMode::Auto);
        assert!(part.contains("in a sandbox (") && part.contains("$TMPDIR (not /tmp)"));
        // Nothing is called a sandbox where there is none.
        for text in [
            said(&bubblewrap, SandboxMode::Off),
            said(&none, SandboxMode::Auto),
        ] {
            assert!(text.contains("Commands run without a sandbox ("), "{text}");
            assert!(!text.contains("run in a sandbox"), "{text}");
        }
        assert!(!said(&bubblewrap, SandboxMode::Off).contains(settings));
        let seatbelt = Capabilities {
            seatbelt: true,
            ..none.clone()
        };
        let mac = said(&seatbelt, SandboxMode::Auto);
        assert!(mac.contains("$TMPDIR (not /tmp)") && !mac.contains("is private"));
        assert!(mac.contains("--disable-sandbox"));
        let appcontainer = Capabilities {
            appcontainer: true,
            ..none
        };
        let windows = said(&appcontainer, SandboxMode::Auto);
        assert!(windows.contains("%TEMP%") && windows.contains("npm scripts"));
    }
}
