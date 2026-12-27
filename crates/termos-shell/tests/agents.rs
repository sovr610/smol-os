// SPDX-License-Identifier: GPL-3.0-or-later
//! The agents of a desktop's panes in the list of agents: what their hooks
//! say, an agent that ends without a word, the way to the one that needs the
//! user, and who may type into one that asks.

mod common;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use termos_core::agents::{Act, Agents, Asks, Calm, Gone, Key, Kind, Place, Question, Row, State};
use termos_core::app::{App, AppAttention, AppEffect};
use termos_core::config::Config;
use termos_core::ids::{ClientId, PaneId};
use termos_core::input::{KeyCode, KeyEvent, Mods, MouseButton, MouseEvent, MouseKind};
use termos_core::paths::Paths;
use termos_core::proto::{ClientMsg, PROTOCOL_VERSION};
use termos_render::caps::Caps;
use termos_render::grid::Grid;
use termos_shell::attention::{AgentEvent, EventKind};
use termos_shell::desktop::SessionRequest;
use termos_shell::{Desktop, DesktopOptions};
use termos_term::pty::PtyEvent;
use tokio::sync::mpsc;

const C: ClientId = ClientId(1);
const COLS: u16 = 100;
const ROWS: u16 = 30;

/// What an app window heard from the desktop.
#[derive(Default)]
struct Heard {
    covered: bool,
    wants: Option<AppAttention>,
    pasted: String,
    placed: Option<Place>,
    focused: usize,
    seen: usize,
}

#[derive(Clone, Default)]
struct Window(Arc<Mutex<Heard>>);

impl Window {
    fn read<T>(&self, f: impl FnOnce(&mut Heard) -> T) -> T {
        f(&mut self.0.lock().expect("lock"))
    }
}

impl App for Window {
    fn title(&self) -> String {
        "Window".into()
    }
    fn attention(&self) -> Option<AppAttention> {
        self.read(|h| h.wants.clone())
    }
    fn placed(&mut self, place: &Place) {
        self.read(|h| h.placed = Some(place.clone()));
    }
    fn focused(&mut self) {
        self.read(|h| h.focused += 1);
    }
    fn covered(&mut self, covered: bool) {
        self.read(|h| h.covered = covered);
    }
    fn seen(&mut self) {
        self.read(|h| h.seen += 1);
    }
    fn handle_key(&mut self, _: KeyEvent) -> AppEffect {
        AppEffect::None
    }
    fn handle_paste(&mut self, text: &str) -> AppEffect {
        self.read(|h| h.pasted.push_str(text));
        AppEffect::None
    }
    fn render(
        &mut self,
        _: ratatui_core::layout::Rect,
        _: &mut ratatui_core::buffer::Buffer,
        _: &termos_render::theme::Theme,
    ) {
    }
}

impl termos_core::app::Launcher for Window {
    fn open(
        &self,
        _: termos_core::app::LaunchKind,
        _: &str,
        _: &termos_core::app::LaunchContext<'_>,
    ) -> Result<Box<dyn App>, String> {
        Ok(Box::new(self.clone()))
    }
}

fn hello() -> ClientMsg {
    ClientMsg::Hello {
        version: PROTOCOL_VERSION,
        caps: Caps::default(),
        cols: COLS,
        rows: ROWS,
    }
}

struct Harness {
    desktop: Desktop,
    agents: Agents,
    window: Window,
    pty_rx: mpsc::Receiver<PtyEvent>,
    grid: Grid,
    _dir: tempfile::TempDir,
}

impl Harness {
    async fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = Paths {
            config_dir: dir.path().join("config"),
            state_dir: dir.path().join("state"),
            runtime_dir: dir.path().join("run"),
            data_dir: dir.path().join("data"),
        };
        std::fs::create_dir_all(&paths.config_dir).expect("mkdir");
        let text = format!(
            "{}[tutorial]\nshow-on-first-run = false\n[status]\nclock = false\n[ui]\nanimations = false\nstart = \"terminal\"\nsplash = false\n[[snippets]]\nname = \"say\"\ncommand = \"echo {{what}}\"\nrun = true\n",
            common::shell_config()
        );
        std::fs::write(paths.config_file(), &text).expect("write config");
        let config = Config::load(&paths.config_file()).expect("valid test config");
        let (tx, pty_rx) = mpsc::channel(1024);
        let (agents, window) = (Agents::default(), Window::default());
        // What the windows of TermOS's own programs run: nothing, here.
        let nothing = if cfg!(windows) { "hostname" } else { "true" };
        let opts = DesktopOptions {
            browser: true,
            clipboard: termos_core::clipboard::ClipboardHistory::shared(50),
            agents: agents.clone(),
            termos_exe: Some(nothing.into()),
            session_name: "test".into(),
            config_path: paths.config_file(),
            paths,
            env_shell: None,
            pane_ids: termos_core::ids::PaneIds::new(),
            pane_env: common::pane_env(),
            cwd: Some(dir.path().to_owned()),
            launcher: Some(Arc::new(window.clone())),
            server_socket: None,
            power: false,
        };
        let mut desktop = Desktop::new(opts, config, tx, COLS, ROWS).expect("desktop starts");
        desktop.handle_client(C, hello());
        let mut h = Self {
            desktop,
            agents,
            window,
            pty_rx,
            grid: Grid::new(COLS, ROWS),
            _dir: dir,
        };
        h.wait_for("a prompt", |s, _| common::has_prompt(s)).await;
        h
    }

    /// As if the user had looked at where the keys go now.
    async fn rest(&self) {
        tokio::time::sleep(Calm::TIME).await;
    }

    fn run(&mut self, command: &str) {
        self.desktop
            .run_as(Some(C), command.parse().expect("a command"));
    }

    fn type_text(&mut self, text: &str) {
        for c in text.chars() {
            let k = match c {
                '\n' => KeyEvent::plain(KeyCode::Enter),
                c => KeyEvent::ch(c),
            };
            self.desktop.handle_client(C, ClientMsg::Key(k));
        }
    }

    fn screen(&mut self) -> String {
        self.desktop.render(C, &mut self.grid);
        self.grid.to_text()
    }

    async fn wait_for(&mut self, what: &str, pred: impl Fn(&str, &Desktop) -> bool) -> String {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let screen = self.screen();
            if pred(&screen, &self.desktop) {
                return screen;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "no {what}; screen:\n{screen}");
            let next =
                tokio::time::timeout(left.min(Duration::from_millis(200)), self.pty_rx.recv());
            if let Ok(Some(ev)) = next.await {
                self.desktop.on_pty(ev);
            }
        }
    }

    fn event(&mut self, pane: PaneId, kind: EventKind, message: &str) {
        self.event_of("conv-1", pane, kind, message);
    }

    fn event_of(&mut self, conversation: &str, pane: PaneId, kind: EventKind, message: &str) {
        self.desktop
            .agent_event(AgentEvent {
                pane: pane.0,
                cli: "claude".into(),
                kind,
                message: message.into(),
                conversation: Some(conversation.into()),
                account: Some("work".into()),
                cwd: Some("/w/app".into()),
                said: None,
                pid: None,
                of_subagent: false,
                reminder: false,
            })
            .expect("a pane");
    }

    /// The list, after a turn of the server's loop.
    fn rows(&mut self) -> Arc<[Row]> {
        self.desktop.list_agents();
        self.agents.rows()
    }

    fn state(&mut self) -> State {
        let rows = self.rows();
        assert_eq!(rows.len(), 1, "{rows:?}");
        rows[0].state
    }
}

#[tokio::test(flavor = "current_thread")]
async fn what_the_hooks_say_is_in_the_list() {
    let mut h = Harness::new().await;
    let pane = h.desktop.focused().expect("a pane");
    assert!(h.rows().is_empty(), "a shell is no agent");
    h.event(pane, EventKind::Started, "");
    let rows = h.rows();
    let r = &rows[0];
    assert_eq!(
        (r.kind, r.who.as_str(), r.state),
        (Kind::Cli, "claude", State::Idle)
    );
    assert_eq!(r.account.as_deref(), Some("work"));
    assert_eq!(r.conversation.as_deref(), Some("conv-1"));
    assert_eq!(r.folder.as_deref(), Some(std::path::Path::new("/w/app")));
    assert_eq!(
        r.place.as_ref().map(|p| (p.session.as_str(), p.pane)),
        Some(("test", pane))
    );
    let key = r.key;
    // Its title, without the sign that turns while it works.
    let title = |h: &mut Harness, t: &str| {
        let bytes = format!("\x1b]0;{t}\x07").into_bytes();
        h.desktop.on_pty(PtyEvent::Output(pane, bytes));
    };
    title(&mut h, "\u{2733} Fix the login");
    assert_eq!(h.rows()[0].title(), "Fix the login");
    let before = h.agents.rows();
    title(&mut h, "\u{2802} Fix the login");
    assert_eq!(before, h.rows(), "nothing new");

    h.event(pane, EventKind::Working, "");
    assert_eq!(h.state(), State::WORKING);
    let since = h.agents.rows()[0].since;
    // A question, and the same one again.
    h.event(pane, EventKind::NeedsYou, "wants to use Bash");
    let first = h.rows()[0].question.clone().expect("a question");
    assert_eq!(
        (h.state(), first.text()),
        (State::Asks, "wants to use Bash")
    );
    assert!(!first.can_answer(), "only in its own window");
    h.event(pane, EventKind::NeedsYou, "wants to use Bash");
    assert_eq!(h.rows()[0].question.as_ref(), Some(&first));
    h.event(pane, EventKind::NeedsYou, "wants to use Edit");
    let second = h.rows()[0].question.clone().expect("a question");
    assert_ne!(second.id(), first.id());
    // Looking around in it is no answer; after a yes it works on, though no
    // hook says so.
    h.desktop
        .handle_client(C, ClientMsg::Key(KeyEvent::plain(KeyCode::Up)));
    assert_eq!(h.state(), State::Asks);
    h.type_text("y");
    assert_eq!(h.state(), State::WORKING);
    assert_eq!(h.agents.rows()[0].since, since, "the same turn");
    h.event(pane, EventKind::Failed, "stopped: signed out");
    assert_eq!(h.state(), State::Failed);
    h.type_text(" ");
    assert_eq!(h.state(), State::Idle, "dealt with");
    // Finished where the user does not look, then seen.
    h.run("workspace.new");
    h.event(pane, EventKind::Done, "All done.");
    let _ = h.screen();
    assert_eq!(h.state(), State::Finished { seen: false });
    h.run("workspace.select 0");
    let _ = h.screen();
    assert_eq!(h.state(), State::Finished { seen: true });
    // The session gets another name; the agent another conversation.
    h.desktop.rename("other");
    assert_eq!(
        h.rows()[0].place.as_ref().map(|p| p.session.as_str()),
        Some("other")
    );
    // Its conversation is shortened in the middle of a turn: it works on.
    h.event(pane, EventKind::Working, "");
    h.event(pane, EventKind::Started, "");
    assert_eq!((h.state(), h.agents.rows()[0].key), (State::WORKING, key));
    h.event_of("conv-2", pane, EventKind::Started, "");
    assert_eq!(h.state(), State::Idle);
    assert_ne!(h.agents.rows()[0].key, key);
    h.event(pane, EventKind::Ended, "");
    assert!(h.rows().is_empty());
    // A closed pane takes its row along, a desktop that ends all of them.
    h.event(pane, EventKind::Working, "");
    h.run("workspace.new");
    let other = h.desktop.focused().expect("a pane");
    h.event(other, EventKind::Working, "");
    assert_eq!(h.rows().len(), 2);
    h.desktop.kill_pane(other);
    assert_eq!(h.rows().len(), 1);
    let agents = h.agents.clone();
    drop(h);
    assert!(agents.rows().is_empty());
}

/// A CLI's own window is an agent before a word from it, or without one: it
/// is not called idle then.
#[tokio::test(flavor = "current_thread")]
async fn a_cli_without_hooks_is_only_known_to_run() {
    let mut h = Harness::new().await;
    h.run("agent.external claude@work");
    let window = h.desktop.focused().expect("its window");
    let rows = h.rows();
    let r = &rows[0];
    assert_eq!(
        (rows.len(), r.who.as_str(), r.state),
        (1, "claude", State::Unknown)
    );
    assert_eq!(r.account.as_deref(), Some("work"));
    h.event(window, EventKind::Started, "");
    assert_eq!(h.state(), State::Idle);
}

/// Killed, or stopped by something its hooks do not tell of: the shell that
/// has the terminal again says so with its next prompt.
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn an_agent_that_ends_without_a_word_is_gone() {
    let mut h = Harness::new().await;
    let pane = h.desktop.focused().expect("a pane");
    let runs = |d: &Desktop| d.pane(pane).expect("the pane").display_name() == "sleep";
    // `sh` marks no commands.
    h.type_text("sleep 300\n");
    h.wait_for("the agent", |_, d| runs(d)).await;
    h.event(pane, EventKind::Working, "");
    h.event(pane, EventKind::NeedsYou, "wants to use Bash");
    h.desktop
        .on_pty(PtyEvent::Output(pane, b"its question ".to_vec()));
    assert_eq!(h.state(), State::Asks, "it is still there");
    let pid = match &h.desktop.pane(pane).expect("the pane").kind {
        termos_shell::desktop::PaneKind::Term { pty, .. } => pty.foreground_pid(),
        termos_shell::desktop::PaneKind::App(_) => None,
    };
    let killed = std::process::Command::new("kill")
        .args(["-9", &pid.expect("its process").to_string()])
        .status();
    assert!(killed.expect("kill").success());
    h.wait_for("its mark to go", |_, d| d.waiting().is_empty())
        .await;
    assert!(h.rows().is_empty());

    // One that asks ends by itself: its question goes with it.
    h.type_text("sleep 3\n");
    h.wait_for("the next one", |_, d| runs(d)).await;
    h.event(pane, EventKind::NeedsYou, "wants to use Bash");
    assert_eq!(h.desktop.waiting().len(), 1);
    h.wait_for("its mark to go", |_, d| d.waiting().is_empty())
        .await;
    assert!(h.rows().is_empty());
    assert!(h.desktop.agents_running().is_empty());
}

/// An agent can print the marks of a shell itself (Claude Code does for
/// screen readers, at each turn's end), and start another one, which has its
/// environment and so its pane: it is still there, and what it asks as well.
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn an_agent_that_goes_on_stays() {
    let mut h = Harness::new().await;
    let pane = h.desktop.focused().expect("a pane");
    let runs = |d: &Desktop| d.pane(pane).expect("the pane").display_name() == "sleep";
    h.type_text("sleep 300\n");
    h.wait_for("the agent", |_, d| runs(d)).await;
    h.event(pane, EventKind::Started, "");
    h.event(pane, EventKind::Working, "");
    let key = h.rows()[0].key;
    let marks = b"\x1b]133;A;redraw=0\x07\x1b]133;C\x07\x1b]133;D\x07".to_vec();
    h.desktop.on_pty(PtyEvent::Output(pane, marks));
    let is_the_same = |h: &mut Harness, state: State| {
        assert_eq!(h.state(), state);
        let row = &h.agents.rows()[0];
        assert_eq!(row.key, key);
        assert_eq!(row.conversation.as_deref(), Some("conv-1"));
    };
    is_the_same(&mut h, State::WORKING);

    // `claude -p` in one of its commands.
    for kind in [EventKind::Started, EventKind::Working] {
        h.event_of("inside", pane, kind, "");
        is_the_same(&mut h, State::WORKING);
    }
    h.event(pane, EventKind::NeedsYou, "wants to use Bash");
    for kind in [EventKind::Working, EventKind::Done, EventKind::Ended] {
        h.event_of("inside", pane, kind, "All done.");
        is_the_same(&mut h, State::Asks);
    }
    assert_eq!(h.desktop.waiting().len(), 1);
    // Whoever asks in this pane, the user has to answer there.
    h.event(pane, EventKind::Working, "");
    h.event_of("inside", pane, EventKind::NeedsYou, "wants to use Edit");
    is_the_same(&mut h, State::Asks);
    // After its turn, another conversation is the user's.
    h.event(pane, EventKind::Done, "All done.");
    h.event_of("conv-2", pane, EventKind::Started, "");
    assert_ne!(h.rows()[0].key, key);
    h.type_text("\u{3}");
    h.desktop
        .handle_client(C, ClientMsg::Key(KeyEvent::ctrl('c')));
    h.wait_for("the shell", |_, d| !runs(d)).await;
}

/// A shell that marks its commands says when one ended.
#[tokio::test(flavor = "current_thread")]
async fn the_end_of_its_command_ends_an_agent() {
    let mut h = Harness::new().await;
    let pane = h.desktop.focused().expect("a pane");
    let prints = |h: &mut Harness, text: &str| {
        let bytes = text.as_bytes().to_vec();
        h.desktop.on_pty(PtyEvent::Output(pane, bytes));
    };
    let runs = "\x1b]133;A\x07$ \x1b]133;B\x07claude\r\n\x1b]133;C\x07";
    prints(&mut h, runs);
    h.event(pane, EventKind::Working, "");
    assert_eq!(h.state(), State::WORKING);
    prints(&mut h, "\x1b]133;D;137\x07");
    assert!(h.rows().is_empty(), "killed");
    // What it finished stays marked until it is seen, elsewhere.
    h.run("workspace.new");
    prints(&mut h, runs);
    h.event(pane, EventKind::Done, "All done.");
    prints(&mut h, "\x1b]133;D;0\x07");
    let _ = h.screen();
    assert!(h.rows().is_empty());
    assert_eq!(h.desktop.waiting().len(), 1);
}

/// Nothing from the control socket gets into an open question, whichever way
/// it takes. The user's own keys do.
#[tokio::test(flavor = "current_thread")]
async fn only_the_user_types_into_a_question() {
    let mut h = Harness::new().await;
    let pane = h.desktop.focused().expect("a pane");
    h.event(pane, EventKind::NeedsYou, "wants to use Bash");
    h.desktop.copy_from_command("echo sneaked-in\n".into());
    let refused = |r: Result<Result<(), String>, String>| {
        let why = r.expect_err("refused");
        assert!(
            why.contains("claude in 0:") && why.contains("only the user answers"),
            "{why}"
        );
    };
    let d = &mut h.desktop;
    refused(d.for_control(|d| d.send_text(None, "echo sneaked-in\r")));
    refused(d.for_control(|d| d.send_text(Some(pane), "\r")));
    refused(d.for_control(|d| d.paste_text(Some(pane), "echo sneaked-in", true)));
    refused(d.for_control(|d| d.send_keys(Some(pane), &[KeyEvent::ch('1')])));
    for command in ["paste", "send-prefix", "snippet.run say"] {
        let cmd: termos_shell::commands::Command = command.parse().expect("a command");
        refused(d.for_control(|d| {
            d.run_as(Some(C), cmd);
            Ok(())
        }));
    }
    assert_eq!(h.state(), State::Asks);
    // Other panes take it, and commands that type nothing run.
    h.run("pane.split-right");
    let other = h.desktop.focused().expect("a pane");
    let d = &mut h.desktop;
    let sent = d.for_control(|d| d.send_text(Some(other), "echo fine\r"));
    assert_eq!(sent, Ok(Ok(())));
    h.wait_for("the other's output", |s, _| s.contains("fine"))
        .await;
    assert!(!h.screen().contains("sneaked-in"));

    // The same for a window of TermOS that asks.
    h.run("agent.open");
    h.window
        .read(|w| w.wants = Some(AppAttention::NeedsYou("asks to run: make".into())));
    let paste = |d: &mut Desktop| d.run_as(Some(C), "paste".parse().expect("a command"));
    assert!(h.desktop.for_control(paste).is_err());
    assert_eq!(h.window.read(|w| w.pasted.clone()), "");
    // One whose last turn failed asks nothing.
    h.window
        .read(|w| w.wants = Some(AppAttention::Failed("lab failed".into())));
    assert!(h.desktop.for_control(paste).is_ok());

    // A person's paste is theirs, and counts as an answer. What they typed
    // may have been a stray key, or the first of several: until the agent
    // goes on, the rest is theirs too.
    h.desktop.focus_pane(Some(pane)).expect("the pane");
    let _ = h.screen();
    h.rest().await;
    h.desktop.handle_client(C, ClientMsg::Paste(": yes".into()));
    let rows = h.rows();
    assert!(rows.iter().all(|r| r.state != State::Asks), "{rows:?}");
    let send = |h: &mut Harness| h.desktop.for_control(|d| d.send_text(Some(pane), "x"));
    let sync = |d: &mut Desktop| d.run_as(Some(C), "workspace.sync".parse().expect("a command"));
    for _ in 0..2 {
        let why = send(&mut h).expect_err("refused");
        assert!(why.contains("the user is answering"), "{why}");
        h.desktop.for_control(sync).expect("types nothing");
    }
    h.type_text("y");
    h.event(pane, EventKind::Working, "");
    assert_eq!(send(&mut h), Ok(Ok(())));
}

/// Something else than the user brings the keys to a pane that asks: a
/// program through the control socket, or another pane that closes. Who types
/// on answers nothing there; where nothing is asked, no key is lost.
#[tokio::test(flavor = "current_thread")]
async fn a_key_meant_for_another_pane_answers_nothing() {
    let mut h = Harness::new().await;
    let asks = h.desktop.focused().expect("a pane");
    h.run("pane.split-right");
    let shell = h.desktop.focused().expect("a pane");
    h.type_text("echo on");
    // The user is in the middle of a sentence. A program shows the agent.
    let to = |h: &mut Harness, pane: PaneId| {
        let shown = h.desktop.for_control(|d| d.bring_to_front(pane));
        shown.expect("not refused").expect("the pane");
    };
    let typed = |h: &Harness, pane: PaneId| -> String {
        h.desktop.read_pane(Some(pane), 50).expect("text").concat()
    };
    to(&mut h, asks);
    h.type_text("exxxe");
    h.wait_for("the keys", |_, d| {
        let text = d.read_pane(Some(asks), 50).expect("text").concat();
        text.contains("exxxe")
    })
    .await;
    // Now it asks, and it happens again.
    to(&mut h, shell);
    h.type_text("e");
    h.event(asks, EventKind::NeedsYou, "wants to use Bash");
    to(&mut h, asks);
    let start = Instant::now();
    while start.elapsed() < Calm::TIME * 2 {
        h.type_text("y");
        h.desktop.handle_client(C, ClientMsg::Paste("yy".into()));
        let _ = h.screen();
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(h.screen().contains("just come forward"), "{}", h.screen());
    assert!(!typed(&h, asks).contains('y'));
    assert_eq!(h.desktop.waiting().len(), 1);
    // The user has seen it: this one is meant.
    h.rest().await;
    h.type_text("y");
    assert!(h.desktop.waiting().is_empty());

    // Who goes there with a key or a click of their own knows it.
    h.event(asks, EventKind::NeedsYou, "wants to use Edit");
    to(&mut h, shell);
    h.rest().await;
    h.type_text("x");
    h.run("pane.focus-left");
    assert_eq!(h.desktop.focused(), Some(asks));
    h.type_text("y");
    assert!(h.desktop.waiting().is_empty());
}

/// A click in the window of an agent that reads the mouse can be the answer,
/// as a key can.
#[tokio::test(flavor = "current_thread")]
async fn a_click_in_the_window_of_an_agent_can_answer() {
    let mut h = Harness::new().await;
    let pane = h.desktop.focused().expect("a pane");
    // One in front that shows what it gets. A shell with line editing (macOS)
    // takes a click for a key of its own.
    #[cfg(unix)]
    {
        h.type_text("cat\n");
        let runs = |d: &Desktop| d.pane(pane).expect("the pane").display_name() == "cat";
        h.wait_for("the agent", |_, d| runs(d)).await;
    }
    h.run("pane.split-right");
    let shell = h.desktop.focused().expect("a pane");
    let mouse = b"\x1b[?1000h\x1b[?1006h".to_vec();
    h.desktop.on_pty(PtyEvent::Output(pane, mouse));
    let click = |h: &mut Harness, x: u16, kind: MouseKind| {
        let m = MouseEvent {
            kind,
            x,
            y: 5,
            mods: Mods::empty(),
        };
        h.desktop.handle_client(C, ClientMsg::Mouse(m));
    };
    let left = MouseKind::Down(MouseButton::Left);
    h.event(pane, EventKind::NeedsYou, "wants to use Bash");
    // The click that goes there mostly only does that; and the wheel turns.
    click(&mut h, 3, left);
    assert_eq!(h.desktop.focused(), Some(pane));
    assert_eq!(h.state(), State::Asks);
    click(&mut h, 3, MouseKind::ScrollUp);
    click(&mut h, 3, MouseKind::Up(MouseButton::Left));
    assert_eq!(h.state(), State::Asks);
    click(&mut h, 3, left);
    assert_eq!(h.state(), State::WORKING);
    assert!(h.desktop.waiting().is_empty());
    // What it needs next is told again.
    h.event(pane, EventKind::NeedsYou, "wants to use Bash");
    assert_eq!(h.state(), State::Asks);
    // A program brings it under the pointer: that click is not for it.
    click(&mut h, 80, left);
    assert_eq!(h.desktop.focused(), Some(shell));
    let shown = h.desktop.for_control(|d| d.bring_to_front(pane));
    shown.expect("not refused").expect("the pane");
    let _ = h.screen();
    // Nor does the program hear that the button was let go again: that alone
    // is a click to some.
    #[cfg(unix)]
    let heard = {
        let seen = |d: &Desktop| {
            let text = d.read_pane(Some(pane), 200).expect("text").concat();
            text.matches("[<0;").count()
        };
        // Presses and releases that did get there, as the terminal echoes them.
        h.wait_for("the clicks before", |_, d| seen(d) == 3).await;
        seen
    };
    click(&mut h, 3, left);
    click(&mut h, 3, MouseKind::Up(MouseButton::Left));
    assert_eq!(h.state(), State::Asks);
    #[cfg(unix)]
    {
        h.rest().await;
        h.type_text("zq");
        h.wait_for("a key after it", |_, d| {
            let text = d.read_pane(Some(pane), 200).expect("text").concat();
            text.contains("zq")
        })
        .await;
        assert_eq!(heard(&h.desktop), 3);
    }
}

/// Stop is Esc in the agent's window, only in the middle of its turn: in a
/// question it would be an answer.
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn stop_presses_esc_while_an_agent_works() {
    let mut h = Harness::new().await;
    let pane = h.desktop.focused().expect("a pane");
    let runs = |d: &Desktop| d.pane(pane).expect("the pane").display_name() == "cat";
    h.type_text("cat -v\n");
    h.wait_for("the agent", |_, d| runs(d)).await;
    h.event(pane, EventKind::Started, "");
    let row = h.rows()[0].clone();
    assert!(!row.can_stop, "it has nothing to stop");
    assert_eq!(h.agents.stop(row.key), Err(Gone));
    h.event(pane, EventKind::Working, "");
    assert!(h.rows()[0].can_stop);
    assert_eq!(h.agents.stop(row.key), Ok(()));
    // It has begun to ask by the time the word gets here.
    h.event(pane, EventKind::NeedsYou, "wants to use Bash");
    let done = h.desktop.take_answers();
    assert!(
        matches!(&done[..], [Err(why)] if why.contains("not working any more")),
        "{done:?}"
    );
    assert!(!h.rows()[0].can_stop);
    assert_eq!(h.agents.stop(row.key), Err(Gone));
    h.event(pane, EventKind::Working, "");
    h.rows();
    assert_eq!(h.agents.stop(row.key), Ok(()));
    assert_eq!(h.desktop.take_answers(), []);
    // It called in another way, and the user has pressed a key there: nobody
    // knows what that was. What cannot be done is not offered.
    h.desktop
        .on_pty(PtyEvent::Output(pane, b"\x1b]9;Look here\x07".to_vec()));
    h.type_text("z");
    assert_eq!(h.state(), State::WORKING);
    assert!(!h.rows()[0].can_stop);
    h.event(pane, EventKind::Working, "");
    assert!(h.rows()[0].can_stop);
    // One Esc: the terminal shows it, and `cat` with the end of the line.
    h.type_text("|\n");
    let screen = h.wait_for("the key", |s, _| s.matches('|').count() == 2);
    let screen = screen.await;
    assert_eq!(screen.matches("^[").count(), 2, "{screen}");
    h.desktop
        .handle_client(C, ClientMsg::Key(KeyEvent::ctrl('c')));
    h.wait_for("the shell", |_, d| !runs(d)).await;
}

/// One in the background has no pane to go to: that it waits is said.
#[tokio::test(flavor = "current_thread")]
async fn a_session_in_the_background_is_no_place_to_go() {
    let mut h = Harness::new().await;
    h.run("agent.waiting");
    assert!(h.screen().contains("no agent is waiting"), "{}", h.screen());
    let seat = h.agents.seat();
    let now = Instant::now();
    let row = |state| Row::new(Key::fresh(), Kind::Background, "claude", state, now);
    seat.set(vec![row(State::Asks)]);
    h.run("agent.waiting");
    let screen = h.screen();
    assert!(
        screen.contains("claude in the background needs"),
        "{screen}"
    );
}

/// A window hears when something is drawn over it, before it draws itself.
#[tokio::test(flavor = "current_thread")]
async fn a_window_hears_what_lies_over_it() {
    let mut h = Harness::new().await;
    h.run("center.open");
    let covered = |h: &mut Harness| {
        let _ = h.screen();
        h.window.read(|w| w.covered)
    };
    assert!(!covered(&mut h));
    // A message has its place in the status line.
    h.desktop
        .post(termos_shell::notify::Level::Warn, "x".repeat(300));
    assert!(!covered(&mut h));
    for box_over in ["palette", "keys", "search.all", "menu"] {
        h.run(box_over);
        assert!(covered(&mut h), "{box_over}");
        h.desktop
            .handle_client(C, ClientMsg::Key(KeyEvent::plain(KeyCode::Esc)));
        assert!(!covered(&mut h), "{box_over}");
    }
    // The logo that greets who attaches: a key takes it away, and counts.
    let config = h._dir.path().join("config/config.toml");
    let text = std::fs::read_to_string(&config).expect("read");
    let text = text.replace("animations = false", "animations = true");
    let text = text.replace("splash = false", "splash = true");
    std::fs::write(&config, text).expect("write");
    h.desktop.reload_config();
    h.desktop.handle_client(C, hello());
    assert!(covered(&mut h), "the logo");
    h.desktop
        .handle_client(C, ClientMsg::Key(KeyEvent::plain(KeyCode::Down)));
    assert!(!covered(&mut h));
    // Another window over it, though the keys stay with the first.
    let window = h.desktop.focused().expect("the window");
    h.run("pane.float");
    assert!(!covered(&mut h), "it is a tile now");
    h.run("pane.new-float");
    assert!(covered(&mut h));
    h.desktop.focus_pane(Some(window)).expect("the window");
    assert!(covered(&mut h));
}

/// While a larger terminal is in use, a smaller one shows a part of the
/// session. What comes from there answers nothing: its user reads the rest
/// first.
#[tokio::test(flavor = "current_thread")]
async fn who_sees_a_part_answers_nothing() {
    const SMALL: ClientId = ClientId(2);
    let mut h = Harness::new().await;
    let pane = h.desktop.focused().expect("a pane");
    let attach = |h: &mut Harness| {
        let small = ClientMsg::Hello {
            version: PROTOCOL_VERSION,
            caps: Caps::default(),
            cols: 40,
            rows: 10,
        };
        h.desktop.handle_client(SMALL, small);
    };
    let key = |h: &mut Harness, client: ClientId| {
        h.desktop
            .handle_client(client, ClientMsg::Key(KeyEvent::ch('y')));
    };
    attach(&mut h);
    key(&mut h, C);
    assert_eq!(h.desktop.cols(), COLS);
    h.event(pane, EventKind::NeedsYou, "wants to use Bash");
    h.rest().await;
    key(&mut h, SMALL);
    assert_eq!(h.desktop.waiting().len(), 1, "it was no answer");
    assert_eq!(h.desktop.cols(), 40, "but shows all from now on");
    h.rest().await;
    key(&mut h, SMALL);
    assert!(h.desktop.waiting().is_empty());

    // A window that counts from when the keys came to it.
    h.run("center.open");
    let focused = |h: &Harness| h.window.read(|w| w.focused);
    key(&mut h, C);
    let before = focused(&h);
    key(&mut h, C);
    assert_eq!(focused(&h), before, "it sees all of it");
    key(&mut h, SMALL);
    assert!(focused(&h) > before);
    let before = focused(&h);
    key(&mut h, SMALL);
    assert_eq!(focused(&h), before);
    // Where it never shows more, no key there is an answer.
    let config = h._dir.path().join("config/config.toml");
    let mut text = std::fs::read_to_string(&config).expect("read");
    text.push_str("[session]\nwindow-size = \"largest\"\n");
    std::fs::write(&config, text).expect("write");
    h.desktop.reload_config();
    key(&mut h, C);
    for _ in 0..3 {
        let before = focused(&h);
        key(&mut h, SMALL);
        assert!(focused(&h) > before);
    }
}

/// The key goes where the first row of the list is, and shows it.
#[tokio::test(flavor = "current_thread")]
async fn the_way_to_the_agent_that_needs_the_user() {
    let mut h = Harness::new().await;
    let shell = h.desktop.focused().expect("a pane");
    h.event(shell, EventKind::NeedsYou, "wants to use Bash");
    // A window over nearly all of the screen, as the command center is.
    h.run("center.open");
    let window = h.desktop.focused().expect("the window");
    assert_ne!(window, shell);
    h.run("agent.waiting");
    assert_eq!(h.desktop.focused(), Some(shell));
    let active = h.desktop.session().active();
    assert_eq!(active.minimized(), [window], "it hid the agent");
    // Back from there; a small window may stay.
    h.run("pane.restore");
    assert_eq!(h.desktop.focused(), Some(window));
    h.run("pane.snap-top");
    h.run("agent.waiting");
    assert_eq!(h.desktop.focused(), Some(shell));
    assert!(h.desktop.session().active().minimized().is_empty());

    // An agent that has asked for longer, in another session: the client is
    // taken there.
    let elsewhere = Place {
        session: "elsewhere".into(),
        pane: PaneId(77),
    };
    let since = Instant::now()
        .checked_sub(Duration::from_secs(60))
        .expect("up for a minute");
    let mut row = Row::new(Key::fresh(), Kind::Cli, "codex", State::Asks, since);
    row.place = Some(elsewhere.clone());
    let seat = h.agents.seat();
    seat.set(vec![row.clone()]);
    assert_eq!(h.rows()[0].place.as_ref(), Some(&elsewhere));
    h.run("agent.waiting");
    assert_eq!(
        h.desktop.take_requests(),
        [SessionRequest::Show {
            client: C,
            to: elsewhere
        }]
    );
    // One that only works there does not call.
    row.state = State::WORKING;
    seat.set(vec![row]);
    h.run("agent.waiting");
    assert!(h.desktop.take_requests().is_empty());
}

/// Windows know where they are, that the keys come to them, and that the user
/// has looked: the first is for the list, the second keeps a key meant for
/// something else from answering a question.
#[tokio::test(flavor = "current_thread")]
async fn a_window_hears_where_it_is_and_when_the_keys_come() {
    let mut h = Harness::new().await;
    h.run("center.open");
    let window = h.desktop.focused().expect("the window");
    let place = |h: &Harness| h.window.read(|w| w.placed.clone()).expect("told");
    assert_eq!(
        (place(&h).session.as_str(), place(&h).pane),
        ("test", window)
    );
    h.desktop.rename("renamed");
    assert_eq!(place(&h).session, "renamed");
    let focused = |h: &Harness| h.window.read(|w| w.focused);
    assert_eq!(focused(&h), 1);
    h.type_text("ab");
    let _ = h.screen();
    assert_eq!(focused(&h), 1, "they came long ago");
    h.run("pane.last");
    h.type_text("x");
    assert_eq!(focused(&h), 1);
    // Not by a command of this client: told before its next key at the latest.
    h.desktop.focus_pane(Some(window)).expect("the window");
    assert_eq!(focused(&h), 1);
    h.type_text("y");
    assert_eq!(focused(&h), 2);
    // They went to what lay over the window, until that closed.
    h.run("palette");
    h.type_text("a");
    assert_eq!(focused(&h), 2);
    h.desktop
        .handle_client(C, ClientMsg::Key(KeyEvent::plain(KeyCode::Esc)));
    assert_eq!(focused(&h), 3);

    // Finished elsewhere: seen when the user comes back.
    h.run("workspace.new");
    let seen = |h: &Harness| h.window.read(|w| w.seen);
    let before = seen(&h);
    h.window
        .read(|w| w.wants = Some(AppAttention::Done("All done.".into())));
    h.desktop.on_pty(PtyEvent::Wake(window));
    let _ = h.screen();
    assert_eq!(seen(&h), before);
    h.run("workspace.select 0");
    let _ = h.screen();
    assert_eq!(seen(&h), before + 1);
}

/// No command answers a question, also not one that opens the window where it
/// could be answered.
#[tokio::test(flavor = "current_thread")]
async fn no_command_answers_a_question() {
    let mut h = Harness::new().await;
    let done = Arc::new(Mutex::new(Vec::<Act>::new()));
    let d = Arc::clone(&done);
    let seat = h.agents.seat_with(move |act| {
        d.lock().expect("lock").push(act);
        true
    });
    let mut row = Row::new(
        Key::fresh(),
        Kind::Own,
        "termos",
        State::Asks,
        Instant::now(),
    );
    let question = Question::new(Asks::Permission, "rm -rf build").answerable(None);
    let id = question.id();
    row.question = Some(question);
    seat.set(vec![row]);
    let mut ran = 0;
    for c in termos_shell::commands::COMMANDS {
        // Not a host that could be reached.
        let arg = match c.name {
            "ssh.open" => Some("-"),
            _ => c.arg,
        };
        for arg in [arg, Some("allow"), Some("1"), None] {
            let text = match arg {
                Some(a) => format!("{} {a}", c.name),
                None => c.name.to_owned(),
            };
            if let Ok(cmd) = text.parse() {
                ran += 1;
                let _ = h.desktop.for_control(|d| d.run_as(Some(C), cmd));
            }
        }
        if h.desktop.quit_reason().is_some() || h.desktop.session().all_panes().len() > 12 {
            h = Harness {
                agents: h.agents.clone(),
                ..Harness::new().await
            };
        }
    }
    assert!(ran > 150, "{ran} commands");
    assert!(done.lock().expect("lock").is_empty());
    let still = h.agents.rows();
    assert!(still[0].question.as_ref().is_some_and(Question::can_answer));
    assert_eq!(h.agents.stop(Key::fresh()), Err(Gone));
    assert_eq!(
        h.agents.answer(id, termos_core::agents::Answer::Deny),
        Ok(())
    );
}
