// SPDX-License-Identifier: GPL-3.0-or-later
//! An agent CLI's window that asks for each new address (`network = "ask"`,
//! D-171, Linux): what stands between its sandbox and the network.
//!
//! The wall itself is [`termos_ai::wall`]; here is who answers it. This process
//! is outside of the sandbox and lives as long as the window. For an address in
//! no list it asks the server (`agent.reach`), where only a key or a click of
//! the user answers. A connection is held for [`HOLD`] meanwhile, as programs
//! give up themselves; the question stays, and its answer counts for the next
//! try.
//!
//! What the user says is kept here for the window, and in [`known`] for later.

pub(crate) mod known;

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use futures_util::future::BoxFuture;
use serde_json::{Value, json};
use termos_ai::external::Preset;
use termos_ai::sandbox::{Capabilities, Network};
use termos_ai::wall::next::Next;
use termos_ai::wall::{self, Asks, Computer, Endpoint, Mode, Rules, Said, Wall, lists};
use termos_core::config::agents::{AgentNetwork, SandboxMode};
use termos_core::hosts::{HostRule, Target};
use termos_core::paths::{Paths, ensure_private_dir};
use termos_core::transport::{ConnectError, Control};
use termos_core::wire::codes;
use termos_devkit::cli_agents::Tool;
use termos_harness::backends::Program;
use termos_harness::claude_box::{self, network};
use tokio::sync::watch;

use known::{Entry, Held, How, Known};

/// How long a connection waits for the user. cargo gives up after 30 s, pip
/// after 15.
const HOLD: Duration = Duration::from_secs(10);

/// Questions of a window at the same time, and how often the user says No
/// before it is asked no more: who is asked all the time says yes to
/// everything.
const MOST_OPEN: usize = 3;
const MOST: usize = 20;

/// How long the server may take to answer what needs no user.
const ANSWER: Duration = Duration::from_secs(5);

// What a program is told, after the address.
const LATER: &str =
    "is not allowed yet: TermOS has asked the user, so try again after their answer";
const OTHERS: &str = "is not allowed yet: the user is asked about three others first, so try again after their answers";
const TOO_MANY: &str = "is not allowed: the user said no too often, and is not asked again until they open this window anew";
const NOBODY: &str = "is not allowed, and nobody can be asked";
const SAID_NO: &str = "is not allowed: the user said no";

/// Why the window of `preset` cannot start as the user wants it, in words that
/// say what to do. `args`: its arguments besides.
pub(crate) fn refused(
    preset: &Preset,
    tool: Option<Tool>,
    args: &[String],
    caps: &Capabilities,
) -> Option<String> {
    let whole = caps.confinement(SandboxMode::Auto) == termos_ai::policy::Confinement::Full;
    let mut given = preset.command.iter().skip(1).chain(args);
    let why = if !cfg!(target_os = "linux") {
        "TermOS can do that on Linux only".to_owned()
    } else if caps.bwrap.is_none() || !whole || caps.missing().is_some() {
        let why = caps.missing();
        let why = why.unwrap_or_else(|| "bubblewrap is not installed".into());
        format!("TermOS's sandbox does not work here: {why}")
    } else if !caps.masks {
        // Whoever reaches Docker's can start something that has the network.
        "bubblewrap is older than 0.5.0 and cannot hide sockets, such as Docker's".into()
    } else if is_claude(preset, tool)
        && given.any(|a| a == "--settings" || a.starts_with("--settings="))
    {
        "TermOS needs Claude Code's option `--settings` for that, and you give it yourself".into()
    } else {
        return None;
    };
    Some(cannot(preset, &why))
}

/// What the user is told instead of a window that would do less.
pub(crate) fn cannot(preset: &Preset, why: &str) -> String {
    let what = match preset.network {
        AgentNetwork::Record => "TermOS is to write down where it goes on the network",
        _ => "TermOS is to ask you before it goes to a new address",
    };
    let (who, name) = (&preset.description, &preset.name);
    format!(
        "{who} was not started. {what}, and that is not possible: {why}.\nTo start it without that, write `network = true` under [agents.external.{name}] in config.toml, or switch it off in Settings (Developer)."
    )
}

/// Whether the preset starts Claude Code itself, whose options we know.
fn is_claude(preset: &Preset, tool: Option<Tool>) -> bool {
    let program = preset.command.first().map(Path::new);
    let stem = program.and_then(Path::file_stem);
    tool == Some(Tool::Claude) && stem.is_some_and(|s| s == Tool::Claude.name())
}

/// The window that is about to start.
pub(crate) struct Window<'a> {
    pub(crate) preset: &'a Preset,
    pub(crate) tool: Option<Tool>,
    pub(crate) paths: &'a Paths,
    pub(crate) home: Option<&'a Path>,
    pub(crate) here: &'a Path,
    /// Claude Code, as the harness would start it.
    pub(crate) claude: Option<&'a Program>,
    /// Codex on a model on this computer: where that answers.
    pub(crate) model: Option<Target>,
    /// Its gate, where the server can ask the user.
    pub(crate) gate: Option<&'a Path>,
    /// A folder of the user's alone, out of sight for every sandbox.
    pub(crate) dir: &'a Path,
}

/// What stands between a window and the network, for as long as this is kept.
pub(crate) struct Walls {
    rules: Arc<Rules>,
    asks: Arc<dyn Asks>,
    on: tokio::runtime::Handle,
    dir: PathBuf,
    starts: Cell<usize>,
    now: RefCell<Option<Wall>>,
    /// To say in the window.
    pub(crate) notes: Vec<String>,
}

impl Walls {
    pub(crate) fn of(w: &Window<'_>) -> Result<Self, String> {
        let limits = limits(w)?;
        let on = runtime().map_err(|e| format!("{e:#}"))?;
        let known = Known::held(w.paths);
        let known = known.map_err(|e| format!("your answers cannot be kept: {e}"))?;
        let project = known::project(w.here, w.home);
        let cli = w.preset.name.clone();
        let asks: Arc<dyn Asks> = if w.preset.network == AgentNetwork::Record {
            Arc::new(Recorder {
                known,
                project,
                cli,
                seen: Mutex::default(),
            })
        } else {
            let desk = w.gate.and_then(|gate| {
                let (socket, session) = crate::inside_termos()?;
                // The program could put a server of its own at that place, which
                // says yes: this goes on with the one that is there now.
                let dir = Held::open(socket.parent()?).ok()?;
                Some(Arc::new(Server {
                    socket: dir.at.join(socket.file_name()?),
                    _dir: dir,
                    session,
                    gate: gate.to_owned(),
                }) as Arc<dyn Desk>)
            });
            Arc::new(User(Arc::new(Asker {
                who: w.preset.description.clone(),
                own: limits.rules.own,
                known,
                project,
                cli,
                desk,
                on: on.clone(),
                now: Mutex::default(),
            })))
        };
        Ok(Self {
            rules: Arc::new(limits.rules),
            asks,
            on,
            dir: w.dir.to_owned(),
            starts: Cell::new(0),
            now: RefCell::default(),
            notes: limits.notes,
        })
    }

    /// A new wall for the next start, and the network of the sandbox behind it.
    /// The one before is gone: a sandbox hands its ports out only once.
    pub(crate) fn start(&self) -> Result<Network, String> {
        self.now.take();
        let n = self.starts.get();
        self.starts.set(n + 1);
        // Each in its own folder: the one before goes a moment later.
        let dir = self.dir.join(n.to_string());
        let made = ensure_private_dir(&dir).map(|()| Endpoint::bind(&dir, &self.rules.doors));
        let endpoint = made.and_then(|e| e);
        let endpoint =
            endpoint.map_err(|e| format!("no way out of the sandbox can be made: {e}"))?;
        let network = endpoint.network();
        let _on = self.on.enter();
        let (rules, asks) = (Arc::clone(&self.rules), Arc::clone(&self.asks));
        let wall = wall::serve(endpoint, rules, asks, Arc::new(Computer));
        self.now.replace(Some(wall));
        Ok(network)
    }

    fn variables(&self) -> Vec<(String, String)> {
        wall::variables(wall::port(&self.rules.doors))
    }

    /// The options with which Claude Code finds the wall: its settings files
    /// count more than its environment, and these more than they do.
    pub(crate) fn options(&self, preset: &Preset, tool: Option<Tool>) -> Vec<String> {
        if !is_claude(preset, tool) {
            return Vec::new();
        }
        let env: serde_json::Map<String, Value> = self
            .variables()
            .into_iter()
            .map(|(k, v)| (k, v.into()))
            .collect();
        vec!["--settings".into(), json!({ "env": env }).to_string()]
    }

    /// Gives the program its way out, and nothing of another one: there can be
    /// a password in that.
    pub(crate) fn apply(&self, cmd: &mut std::process::Command) {
        let set: Vec<OsString> = cmd.get_envs().map(|(k, _)| k.to_owned()).collect();
        let inherited = std::env::vars_os().map(|(k, _)| k);
        for name in inherited.chain(set) {
            if name.to_str().is_some_and(wall::is_about_a_proxy) {
                cmd.env_remove(name);
            }
        }
        cmd.envs(self.variables());
    }
}

/// A runtime of its own, for as long as this process lives.
fn runtime() -> anyhow::Result<tokio::runtime::Handle> {
    let runtime = crate::runtime()?;
    let on = runtime.handle().clone();
    std::thread::Builder::new()
        .name("wall".into())
        .spawn(move || runtime.block_on(std::future::pending::<()>()))?;
    Ok(on)
}

/// What the window reaches without a question.
fn limits(w: &Window<'_>) -> Result<network::Limits, String> {
    let list = format!("`hosts` under [agents.external.{}]", w.preset.name);
    let mut needs = match w.tool {
        Some(Tool::Claude) => lists::CLAUDE,
        Some(Tool::Codex) => lists::CODEX,
        Some(Tool::Gemini) => lists::GEMINI,
        _ => lists::NOTHING,
    };
    if w.model.is_some() {
        needs.needs = lists::NOTHING.needs;
    }
    if w.preset.network == AgentNetwork::Record {
        // These are to be written down as well.
        needs = lists::NOTHING;
    }
    let of = network::Of {
        who: &w.preset.description,
        needs,
        list: &list,
    };
    let hosts = &w.preset.hosts;
    if let Some(claude) = w.claude {
        return claude_box::for_a_window(&of, hosts, claude, w.here);
    }
    // Their settings are not read: what they name there is asked for.
    let servers = ["OPENAI_BASE_URL", "GOOGLE_GEMINI_BASE_URL"];
    let servers = servers.iter().filter_map(|n| std::env::var(n).ok());
    let servers = servers.filter_map(|url| Target::of_url(&url).ok());
    let users = hosts
        .iter()
        .filter_map(|h| HostRule::parse(h).ok())
        .chain(servers.chain(w.model.clone()).map(HostRule::from));
    let next = Next::of(&|name| std::env::var(name).ok().map(Into::into))?;
    Ok(network::Limits::new(&of, Mode::Listed, users, next))
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `network = "record"`: nobody is asked, and where it goes is written down at
/// once, as closing the window ends this process.
struct Recorder {
    known: Known,
    project: PathBuf,
    cli: String,
    seen: Mutex<std::collections::BTreeSet<String>>,
}

impl Asks for Recorder {
    fn ask<'a>(&'a self, to: &'a Target, _: Option<IpAddr>) -> BoxFuture<'a, Said> {
        let host = to.to_string();
        let mut seen = lock(&self.seen);
        if seen.len() < wall::rules::MOST && seen.insert(host.clone()) {
            let entry = Entry {
                folder: self.project.clone(),
                cli: self.cli.clone(),
                host,
                inward: None,
                how: How::Reached,
            };
            if let Err(e) = self.known.add(entry) {
                tracing::warn!("where the window went was not written down: {e}");
            }
        }
        drop(seen);
        Box::pin(std::future::ready(Said::Yes))
    }
}

/// Where the user is asked, and told something.
trait Desk: Send + Sync {
    /// Asks, and waits for the answer.
    fn ask(&self, about: Value) -> BoxFuture<'static, Result<Value, ConnectError>>;
    fn tell(&self, text: String) -> BoxFuture<'static, ()>;
}

/// The server whose window this is.
struct Server {
    socket: PathBuf,
    /// The socket's folder, as it was before the program began.
    _dir: Held,
    session: String,
    gate: PathBuf,
}

impl Desk for Server {
    fn ask(&self, mut about: Value) -> BoxFuture<'static, Result<Value, ConnectError>> {
        let socket = self.socket.clone();
        about["gate"] = json!(self.gate);
        Box::pin(async move {
            let late = |_| ConnectError::NoServer(socket.clone());
            let opened = tokio::time::timeout(ANSWER, Control::open(&socket)).await;
            let mut control = opened.map_err(late)??;
            control.call("agent.reach", Some(about)).await
        })
    }

    fn tell(&self, text: String) -> BoxFuture<'static, ()> {
        let (socket, session) = (self.socket.clone(), self.session.clone());
        Box::pin(async move {
            let notice = json!({ "text": text, "level": "warn", "session": session });
            let told = async {
                let mut control = Control::open(&socket).await?;
                control.call("notify.send", Some(notice)).await
            };
            if !matches!(tokio::time::timeout(ANSWER, told).await, Ok(Ok(_))) {
                tracing::warn!("{text} (the session was not told)");
            }
        })
    }
}

/// Asks the user, through the server.
struct User(Arc<Asker>);

struct Asker {
    who: String,
    /// What it goes to by itself.
    own: lists::List,
    known: Known,
    project: PathBuf,
    cli: String,
    /// `None`: this is no window of a TermOS that could ask.
    desk: Option<Arc<dyn Desk>>,
    on: tokio::runtime::Handle,
    now: Mutex<Now>,
}

/// An address, and the machine in the user's own network that it leads to,
/// where the question is about that.
type What = (String, Option<IpAddr>);

#[derive(Default)]
struct Now {
    /// What was asked: `None` while there is no answer.
    asked: BTreeMap<What, watch::Receiver<Option<Said>>>,
    /// The user was told that no more are asked, and why.
    told: bool,
}

impl Asks for User {
    fn ask<'a>(&'a self, to: &'a Target, leads_to: Option<IpAddr>) -> BoxFuture<'a, Said> {
        Box::pin(async move {
            let mut answer = match self.0.asked(to, leads_to) {
                Ok(answer) => answer,
                Err(said) => return said,
            };
            let said = answer.wait_for(Option::is_some);
            match tokio::time::timeout(HOLD, said).await {
                Ok(Ok(said)) => said.unwrap_or(Said::No(None)),
                // No more is there who asks.
                Ok(Err(_)) => Said::No(Some(NOBODY)),
                Err(_) => Said::No(Some(LATER)),
            }
        })
    }
}

impl Asker {
    fn entry(&self, (host, inward): &What) -> Entry {
        Entry {
            folder: self.project.clone(),
            cli: self.cli.clone(),
            host: host.clone(),
            inward: *inward,
            how: How::Always,
        }
    }

    /// The question about `to`, a new one where there is none; or what is
    /// known without one.
    fn asked(
        self: &Arc<Self>,
        to: &Target,
        leads_to: Option<IpAddr>,
    ) -> Result<watch::Receiver<Option<Said>>, Said> {
        let what = (to.to_string(), leads_to);
        // Each time anew: another window can have been told, or the user has
        // taken it back.
        if self.known.has(&self.entry(&what)) {
            return Err(Said::Yes);
        }
        let mut now = lock(&self.now);
        if let Some(asked) = now.asked.get(&what) {
            return Ok(asked.clone());
        }
        let no = |why| Err(Said::No(Some(why)));
        if self.desk.is_none() {
            return no(NOBODY);
        }
        let all = now.asked.values().map(|a| *a.borrow());
        let (open, others): (Vec<_>, Vec<_>) = all.partition(Option::is_none);
        if open.len() >= MOST_OPEN {
            return no(OTHERS);
        }
        let refused = others.iter().filter(|a| **a != Some(Said::Yes)).count();
        if refused >= MOST {
            if !std::mem::replace(&mut now.told, true) {
                self.tell(format!(
                    "You said No to {} {MOST} times. TermOS refuses it all new addresses now, until you open its window again.",
                    self.who
                ));
            }
            return no(TOO_MANY);
        }
        let (says, hears) = watch::channel(None);
        now.asked.insert(what.clone(), hears.clone());
        let (me, to) = (Arc::clone(self), to.clone());
        self.on.spawn(async move {
            match me.answer(&to, leads_to, &what).await {
                Some(said) => {
                    let _ = says.send(Some(said));
                }
                // The next try asks again.
                None => {
                    lock(&me.now).asked.remove(&what);
                }
            }
        });
        Ok(hears)
    }

    /// Asks, and waits for as long as it takes. `None`: there is no answer.
    async fn answer(&self, to: &Target, leads_to: Option<IpAddr>, what: &What) -> Option<Said> {
        let why = self.own.looks_for(to).map(|what| {
            let who = &self.who;
            format!("{who} itself looks there for {what} at each start, and works without.")
        });
        let about = json!({
            "who": self.who,
            "host": to.host.to_string(),
            "port": to.port,
            "leads_to": leads_to,
            "is_here": leads_to.is_some_and(wall::place::is_mine),
            "why": why,
        });
        let said = match self.desk.as_ref()?.ask(about).await {
            Ok(said) => said,
            Err(ConnectError::Rpc(e)) if e.code == codes::METHOD_NOT_FOUND => {
                if !std::mem::replace(&mut lock(&self.now).told, true) {
                    self.tell(format!(
                        "{} wants to reach {to}, and the running TermOS is too old to ask you: restart it (termos kill-server).",
                        self.who
                    ));
                }
                return None;
            }
            Err(e) => {
                tracing::warn!("nobody was asked about an address: {e}");
                return None;
            }
        };
        match said["answer"].as_str()? {
            "allow" => Some(Said::Yes),
            "always" => {
                if let Err(e) = self.known.add(self.entry(what)) {
                    self.tell(format!(
                        "{} may reach {to} in this window only, as your answer could not be kept: {e}",
                        self.who
                    ));
                    return Some(Said::Yes);
                }
                // From the file from now on, where the user can take it back.
                lock(&self.now).asked.remove(what);
                Some(Said::Yes)
            }
            _ => Some(Said::No(Some(SAID_NO))),
        }
    }

    /// Says something in the session: the window is the program's.
    fn tell(&self, text: String) {
        if let Some(desk) = &self.desk {
            self.on.spawn(desk.tell(text));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A user whom the test plays: each question comes with where its answer
    /// goes.
    struct Played {
        asked: tokio::sync::mpsc::UnboundedSender<(Value, tokio::sync::oneshot::Sender<Value>)>,
        told: Mutex<Vec<String>>,
        is_old: bool,
    }

    impl Desk for Played {
        fn ask(&self, about: Value) -> BoxFuture<'static, Result<Value, ConnectError>> {
            let (says, hears) = tokio::sync::oneshot::channel();
            let no = termos_core::wire::RpcError::new(codes::METHOD_NOT_FOUND, "no such method");
            if self.is_old {
                return Box::pin(std::future::ready(Err(ConnectError::Rpc(no))));
            }
            self.asked.send((about, says)).expect("the test listens");
            Box::pin(async move {
                let gone = |_| ConnectError::Protocol("let go".into());
                hears.await.map_err(gone)
            })
        }

        fn tell(&self, text: String) -> BoxFuture<'static, ()> {
            lock(&self.told).push(text);
            Box::pin(std::future::ready(()))
        }
    }

    type Asked = tokio::sync::mpsc::UnboundedReceiver<(Value, tokio::sync::oneshot::Sender<Value>)>;

    struct Test {
        user: User,
        desk: Arc<Played>,
        asked: Asked,
        _dir: tempfile::TempDir,
    }

    impl Test {
        fn new(is_old: bool) -> Self {
            let dir = tempfile::tempdir().expect("tempdir");
            let (asks, asked) = tokio::sync::mpsc::unbounded_channel();
            let desk = Arc::new(Played {
                asked: asks,
                told: Mutex::default(),
                is_old,
            });
            let paths = Paths {
                config_dir: dir.path().join("c"),
                state_dir: dir.path().join("s"),
                runtime_dir: dir.path().join("r"),
                data_dir: dir.path().join("d"),
            };
            let user = User(Arc::new(Asker {
                who: "Codex CLI".into(),
                own: lists::CODEX,
                known: Known::of(&paths),
                project: "/w/app".into(),
                cli: "claude".into(),
                desk: Some(Arc::clone(&desk) as _),
                on: tokio::runtime::Handle::current(),
                now: Mutex::default(),
            }));
            Self {
                user,
                desk,
                asked,
                _dir: dir,
            }
        }

        async fn wants(&self, host: &str) -> Said {
            let to = Target::of_authority(host, Some(443)).expect("an address");
            self.user.ask(&to, None).await
        }

        /// The next question, which has to be about `host`, gets this answer.
        fn says(&mut self, host: &str, answer: &str) {
            let (about, says) = self.asked.try_recv().expect("a question");
            assert_eq!(about["host"], host);
            let _ = says.send(json!({ "state": "answered", "answer": answer }));
        }

        fn told(&self) -> Vec<String> {
            lock(&self.desk.told).clone()
        }
    }

    /// The connection is held for ten seconds. The question stays, and its
    /// answer counts for the next try.
    #[tokio::test(start_paused = true)]
    async fn an_answer_counts_for_the_next_try() {
        let mut t = Test::new(false);
        let start = tokio::time::Instant::now();
        assert_eq!(t.wants("crates.io").await, Said::No(Some(LATER)));
        // Before pip and cargo give up themselves.
        assert_eq!(start.elapsed(), Duration::from_secs(10));
        // The same question, not another: for either of the web's ports.
        assert_eq!(t.wants("crates.io:80").await, Said::No(Some(LATER)));
        t.says("crates.io", "allow");
        assert_eq!(t.wants("crates.io").await, Said::Yes);
        assert_eq!(t.wants("crates.io").await, Said::Yes, "for the window");
        assert!(t.asked.try_recv().is_err());

        let (no, ()) = tokio::join!(t.user.0.clone().no("evil.example"), async {
            tokio::task::yield_now().await;
            let (_, says) = t.asked.recv().await.expect("a question");
            let _ = says.send(json!({ "state": "answered", "answer": "deny" }));
        });
        assert_eq!(no, Said::No(Some(SAID_NO)));
        assert_eq!(t.wants("evil.example").await, Said::No(Some(SAID_NO)));
        assert!(t.asked.try_recv().is_err(), "no is no");
        // What it asks for unasked the user is told.
        for (host, says) in [("github.com", true), ("crates.example", false)] {
            t.wants(host).await;
            let (about, says_what) = t.asked.try_recv().expect("a question");
            let why = about["why"].as_str().unwrap_or_default();
            assert_eq!(why.contains("new plugins at each start"), says, "{about}");
            let _ = says_what.send(json!({ "state": "answered", "answer": "deny" }));
        }
        // Nobody answered, and nobody ever will: it is asked anew.
        assert_eq!(t.wants("gone.example").await, Said::No(Some(LATER)));
        drop(t.asked.try_recv().expect("a question"));
        tokio::task::yield_now().await;
        assert_eq!(t.wants("gone.example").await, Said::No(Some(LATER)));
        t.says("gone.example", "deny");
    }

    impl Asker {
        async fn no(self: Arc<Self>, host: &str) -> Said {
            let to = Target::parse(host, 443).expect("a host");
            User(self).ask(&to, None).await
        }
    }

    /// Whoever is asked all the time says yes to everything.
    #[tokio::test(start_paused = true)]
    async fn a_flood_brings_three_questions_and_ends_after_twenty() {
        let mut t = Test::new(false);
        let many = (0..40).map(|n| {
            let to = Target::parse(&format!("h{n}.example"), 443).expect("a host");
            let user = Arc::clone(&t.user.0);
            async move { User(user).ask(&to, None).await }
        });
        let said = futures_util::future::join_all(many).await;
        let of = |why| said.iter().filter(|s| **s == Said::No(Some(why))).count();
        assert_eq!((of(LATER), of(OTHERS)), (MOST_OPEN, 40 - MOST_OPEN));
        for n in 0..MOST_OPEN {
            t.says(&format!("h{n}.example"), "deny");
        }
        tokio::task::yield_now().await;
        assert!(t.asked.try_recv().is_err());
        for n in MOST_OPEN..MOST {
            assert_eq!(
                t.wants(&format!("h{n}.example")).await,
                Said::No(Some(LATER))
            );
            t.says(&format!("h{n}.example"), "deny");
            tokio::task::yield_now().await;
        }
        assert!(t.told().is_empty());
        for _ in 0..2 {
            assert_eq!(t.wants("one.more.example").await, Said::No(Some(TOO_MANY)));
        }
        tokio::task::yield_now().await;
        assert!(t.asked.try_recv().is_err());
        assert_eq!(t.told().len(), 1, "once: {:?}", t.told());
        // What was allowed before, and is not asked for, goes on.
        let known = &t.user.0.known;
        let old = t.user.0.entry(&("old.example".into(), None));
        known.add(old).expect("written");
        assert_eq!(t.wants("old.example").await, Said::Yes);
    }

    /// On a long day with an honest program each of its questions gets a yes:
    /// it is asked on. So it is where nobody could hear the question.
    #[tokio::test(start_paused = true)]
    async fn only_questions_without_a_yes_wear_the_user_out() {
        let mut t = Test::new(false);
        for n in 0..2 * MOST {
            let host = format!("h{n}.example");
            assert_eq!(t.wants(&host).await, Said::No(Some(LATER)));
            t.says(&host, if n % 2 == 0 { "allow" } else { "always" });
            tokio::task::yield_now().await;
            assert_eq!(t.wants(&host).await, Said::Yes);
        }
        for _ in 0..2 * MOST {
            assert_eq!(t.wants("gone.example").await, Said::No(Some(LATER)));
            drop(t.asked.try_recv().expect("a question"));
            tokio::task::yield_now().await;
        }
        assert!(t.told().is_empty(), "{:?}", t.told());
    }

    #[tokio::test(start_paused = true)]
    async fn always_is_kept_until_it_is_taken_back() {
        let mut t = Test::new(false);
        assert_eq!(t.wants("crates.io").await, Said::No(Some(LATER)));
        t.says("crates.io", "always");
        tokio::task::yield_now().await;
        assert_eq!(t.wants("crates.io").await, Said::Yes);
        let all = t.user.0.known.all().expect("a list");
        assert_eq!(all, [t.user.0.entry(&("crates.io".into(), None))]);
        // Where it leads is another question.
        let to = Target::parse("crates.io", 443).expect("a host");
        let inward = t.user.ask(&to, Some([10, 0, 0, 5].into())).await;
        assert_eq!(inward, Said::No(Some(LATER)));
        let (about, says) = t.asked.try_recv().expect("a question");
        assert_eq!(about["leads_to"], "10.0.0.5");
        let _ = says.send(json!({ "state": "answered", "answer": "always" }));
        tokio::task::yield_now().await;
        assert_eq!(t.user.ask(&to, Some([10, 0, 0, 5].into())).await, Said::Yes);
        // Another machine there: whoever has the name can have moved it.
        let other = t.user.ask(&to, Some([10, 0, 0, 1].into())).await;
        assert_eq!(other, Said::No(Some(LATER)));
        let (about, says) = t.asked.try_recv().expect("a question");
        assert_eq!(about["leads_to"], "10.0.0.1");
        drop(says);
        // In the middle of the window's life.
        t.user.0.known.forget(|_| true).expect("forgotten");
        assert_eq!(t.wants("crates.io").await, Said::No(Some(LATER)));
        t.says("crates.io", "allow");
        assert!(t.user.0.known.all().expect("a list").is_empty());
    }

    /// It is refused, and the user hears why.
    #[tokio::test(start_paused = true)]
    async fn an_older_server_refuses() {
        let t = Test::new(true);
        for _ in 0..2 {
            assert_eq!(t.wants("crates.io").await, Said::No(Some(NOBODY)));
        }
        let told = t.told();
        assert_eq!(told.len(), 1, "{told:?}");
        assert!(told[0].contains("too old to ask you: restart it"));
    }

    #[test]
    fn a_window_that_cannot_ask_says_why_and_what_to_do() {
        use termos_ai::sandbox::Landlock;
        let preset = Preset {
            name: "claude".into(),
            command: vec!["claude".into()],
            description: "Claude Code".into(),
            sandbox: true,
            network: AgentNetwork::Ask,
            hosts: Vec::new(),
            write_paths: Vec::new(),
            install: None,
        };
        let caps = Capabilities {
            bwrap: Some("/usr/bin/bwrap".into()),
            masks: true,
            landlock: Landlock::Full,
            ..Capabilities::none()
        };
        let claude = Some(Tool::Claude);
        let refused = |caps: &Capabilities, args: &[&str]| {
            let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
            refused(&preset, claude, &args, caps)
        };
        if !cfg!(target_os = "linux") {
            let why = refused(&caps, &[]).expect("not here");
            assert!(why.contains("on Linux only"), "{why}");
            return;
        }
        assert_eq!(refused(&caps, &["fix it"]), None);
        let why = refused(&caps, &["--settings=x.json"]).expect("a reason");
        assert!(why.contains("you give it yourself"), "{why}");
        let old = Capabilities {
            masks: false,
            ..caps.clone()
        };
        let why = refused(&old, &[]).expect("a reason");
        assert!(why.contains("older than 0.5.0"), "{why}");
        let less = Capabilities {
            bwrap: None,
            ..caps
        };
        let why = refused(&less, &[]).expect("a reason");
        assert!(why.starts_with("Claude Code was not started. "), "{why}");
        assert!(
            why.contains("`network = true` under [agents.external.claude]"),
            "{why}"
        );
    }
}
