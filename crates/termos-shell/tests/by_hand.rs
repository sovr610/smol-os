// SPDX-License-Identifier: GPL-3.0-or-later
//! Antigravity CLI, which only the user types into (D-156): what an agent or
//! a script sends there, what TermOS would send as a first message, and what
//! the user sends there from another window.

// There no script stands in for a program: most of this file rests.
#![cfg_attr(windows, allow(dead_code))]

mod common;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[cfg(unix)]
use termos_core::agents::State;
use termos_core::agents::{Agents, Row};
use termos_core::app::{
    AccountInfo, App, AppEffect, LaunchContext, LaunchKind, Launcher, WorktreeLayout,
};
use termos_core::config::Config;
use termos_core::ids::{ClientId, PaneId};
use termos_core::input::{KeyCode, KeyEvent};
use termos_core::paths::Paths;
use termos_core::proto::{ClientMsg, PROTOCOL_VERSION, ServerMsg};
use termos_render::caps::Caps;
use termos_render::grid::Grid;
use termos_shell::attention::{AgentEvent, EventKind};
use termos_shell::{Desktop, DesktopOptions};
use termos_term::pty::PtyEvent;
use tokio::sync::mpsc;

const C: ClientId = ClientId(1);
const COLS: u16 = 160;
const ROWS: u16 = 30;

/// What the user wrote somewhere else, for an agent.
const TEXT: &str = "Why is `add` wrong?\nIt says 5.";
/// Why nothing got there.
const REFUSED: &str = "only the user types into Antigravity CLI, so nothing was typed there";

/// A window with something for an agent: `s` sends it as a review of the
/// project, `w` as one of a worktree, and `c` opens Antigravity CLI in its
/// place.
struct Window(PathBuf);

impl App for Window {
    fn title(&self) -> String {
        "Window".into()
    }
    fn handle_key(&mut self, key: KeyEvent) -> AppEffect {
        let tell = |worktree: Option<&str>, dir: PathBuf| AppEffect::TellAgent {
            worktree: worktree.map(str::to_owned),
            dir,
            text: TEXT.into(),
            paste: false,
        };
        match key.code {
            KeyCode::Char('s') => tell(None, self.0.clone()),
            KeyCode::Char('w') => tell(Some("fix"), self.0.join("fix")),
            KeyCode::Char('c') => AppEffect::Instead {
                command: "agent.external antigravity".into(),
                dir: Some(self.0.clone()),
                first: Some(TEXT.into()),
            },
            _ => AppEffect::None,
        }
    }
    fn render(
        &mut self,
        _: ratatui_core::layout::Rect,
        _: &mut ratatui_core::buffer::Buffer,
        _: &termos_render::theme::Theme,
    ) {
    }
}

/// The CLIs of this computer: Antigravity alone. Its folder has a worktree.
struct Computer(PathBuf);

impl Launcher for Computer {
    fn open(&self, _: LaunchKind, _: &str, _: &LaunchContext<'_>) -> Result<Box<dyn App>, String> {
        Ok(Box::new(Window(self.0.clone())))
    }
    fn accounts(&self, _: &LaunchContext<'_>) -> Vec<AccountInfo> {
        vec![AccountInfo {
            cli: "antigravity".into(),
            cli_title: "Antigravity CLI".into(),
            name: "default".into(),
            title: "default".into(),
            active: true,
            installed: true,
        }]
    }
    fn worktree(&self, name: &str, _: &LaunchContext<'_>) -> Result<WorktreeLayout, String> {
        Ok(WorktreeLayout {
            name: "fix".into(),
            path: self.0.join("fix"),
            agent: Some("antigravity".into()),
            servers: Vec::new(),
            note: (name == "noted").then(|| "its servers were not started".into()),
            task: TEXT.into(),
        })
    }
}

struct Harness {
    desktop: Desktop,
    agents: Agents,
    pty_rx: mpsc::Receiver<PtyEvent>,
    grid: Grid,
    outbox: Vec<ServerMsg>,
    dir: tempfile::TempDir,
}

/// A program made of shell. It is written by another process: one that a test
/// starts meanwhile could hold it open.
#[cfg(unix)]
fn script(at: &std::path::Path, body: &str) {
    let made = std::process::Command::new("/bin/sh")
        .args([
            "-c",
            "printf '%s' \"$2\" > \"$1\" && chmod 755 \"$1\"",
            "sh",
        ])
        .arg(at)
        .arg(body)
        .status();
    assert!(made.expect("sh").success());
}

/// A program that takes pastes, and keeps every byte that it gets in `got`;
/// how it was started is in `args`.
#[cfg(unix)]
fn stand_in(dir: &std::path::Path, name: &str) -> PathBuf {
    let at = dir.join(name);
    let body = format!(
        "#!/bin/sh\nfor a in \"$@\"; do echo \"[$a]\"; done >> '{0}/args'\n\
         stty raw -echo\nprintf '\\033[?2004hready'\ncat >> '{0}/got'\n",
        dir.display()
    );
    script(&at, &body);
    at
}

impl Harness {
    async fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        // cmd.exe cannot start in a `\\\\?\\` folder.
        let root = termos_core::paths::plain(dir.path().canonicalize().expect("a folder"));
        std::fs::create_dir(root.join("fix")).expect("mkdir");
        let paths = Paths {
            config_dir: root.join("config"),
            state_dir: root.join("state"),
            runtime_dir: root.join("run"),
            data_dir: root.join("data"),
        };
        std::fs::create_dir_all(&paths.config_dir).expect("mkdir");
        let text = format!(
            "{}[tutorial]\nshow-on-first-run = false\n[status]\nclock = false\n[ui]\nanimations = false\nstart = \"terminal\"\nsplash = false\n[session]\nrestore-programs = [\"agy\"]\n[[snippets]]\nname = \"say\"\ncommand = \"no-such-program it\"\nrun = true\n",
            common::shell_config()
        );
        std::fs::write(paths.config_file(), &text).expect("write config");
        let config = Config::load(&paths.config_file()).expect("valid test config");
        let (tx, pty_rx) = mpsc::channel(1024);
        let agents = Agents::default();
        #[cfg(unix)]
        let exe = stand_in(&root, "termos");
        #[cfg(windows)]
        let exe = PathBuf::from("hostname");
        let opts = DesktopOptions {
            browser: true,
            clipboard: termos_core::clipboard::ClipboardHistory::shared(50),
            agents: agents.clone(),
            termos_exe: Some(exe),
            session_name: "test".into(),
            config_path: paths.config_file(),
            paths,
            env_shell: None,
            pane_ids: termos_core::ids::PaneIds::new(),
            pane_env: common::pane_env(),
            cwd: Some(root.clone()),
            launcher: Some(Arc::new(Computer(root))),
            server_socket: None,
            power: false,
        };
        let mut desktop = Desktop::new(opts, config, tx, COLS, ROWS).expect("desktop starts");
        desktop.handle_client(
            C,
            ClientMsg::Hello {
                version: PROTOCOL_VERSION,
                caps: Caps::default(),
                cols: COLS,
                rows: ROWS,
            },
        );
        let mut h = Self {
            desktop,
            agents,
            pty_rx,
            grid: Grid::new(COLS, ROWS),
            outbox: Vec::new(),
            dir,
        };
        h.wait_for("a prompt", |s, _| common::has_prompt(s)).await;
        h
    }

    fn screen(&mut self) -> String {
        self.outbox
            .extend(self.desktop.take_outbox().into_iter().map(|(_, m)| m));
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

    fn run(&mut self, command: &str) {
        self.desktop
            .run_as(Some(C), command.parse().expect("a command"));
    }

    /// The same, asked for through the control socket.
    fn asked_to_run(&mut self, command: &str) -> Result<(), String> {
        let command = command.parse().expect("a command");
        self.desktop.for_control(|d| d.run_as(Some(C), command))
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

    fn focused(&self) -> PaneId {
        self.desktop.focused().expect("a pane")
    }

    fn prints(&mut self, pane: PaneId, text: &str) {
        let bytes = text.as_bytes().to_vec();
        self.desktop.on_pty(PtyEvent::Output(pane, bytes));
    }

    /// The shell in `pane` ran a command, which failed.
    fn a_command_fails(&mut self, pane: PaneId) {
        self.prints(
            pane,
            "\x1b]133;A\x07$ \x1b]133;B\x07make test\r\n\x1b]133;C\x07error: x\r\n\x1b]133;D;2\x07\x1b]133;A\x07",
        );
    }

    fn hook(&mut self, pane: PaneId, kind: EventKind) {
        self.desktop
            .agent_event(AgentEvent {
                pane: pane.0,
                cli: "claude".into(),
                kind,
                message: String::new(),
                conversation: Some("conv-1".into()),
                account: None,
                cwd: None,
                said: None,
                pid: None,
                of_subagent: false,
                reminder: false,
            })
            .expect("a pane");
    }

    fn rows(&mut self) -> Arc<[Row]> {
        self.desktop.list_agents();
        self.agents.rows()
    }

    /// The last thing put on the user's clipboard.
    fn copied(&mut self) -> Option<String> {
        let _ = self.screen();
        self.outbox.iter().rev().find_map(|m| match m {
            ServerMsg::Clipboard(t) => Some(t.clone()),
            _ => None,
        })
    }

    #[cfg(unix)]
    fn file(&self, name: &str) -> String {
        std::fs::read_to_string(self.dir.path().join(name)).unwrap_or_default()
    }

    /// Antigravity CLI in a window of its own, ready for the user.
    #[cfg(unix)]
    async fn opened(&mut self) -> PaneId {
        self.run("agent.external antigravity");
        self.wait_for("the stand-in", |s, _| s.contains("ready"))
            .await;
        self.focused()
    }

    /// What the program has got when the user has typed `mark` there: what was
    /// sent before that has arrived by then.
    #[cfg(unix)]
    async fn got_until(&mut self, pane: PaneId, mark: &str) -> String {
        self.desktop.focus_pane(Some(pane)).expect("the pane");
        self.type_text(mark);
        let file = self.dir.path().join("got");
        let got = move || std::fs::read_to_string(&file).unwrap_or_default();
        let there = got.clone();
        self.wait_for("what was typed", |_, _| there().ends_with(mark))
            .await;
        got()
    }
}

/// Everything that a control client can do to get text into `pane`, but for
/// an open question.
fn an_agent_tries(h: &mut Harness, pane: PaneId) {
    h.desktop.focus_pane(Some(pane)).expect("the pane");
    h.desktop.copy_from_command("sneaked in".into());
    let refused = |r: Result<Result<(), String>, String>| {
        assert_eq!(r.expect_err("refused"), REFUSED);
    };
    let d = &mut h.desktop;
    refused(d.for_control(|d| d.send_text(Some(pane), "sneaked in\r")));
    refused(d.for_control(|d| d.send_text(None, "sneaked in\r")));
    refused(d.for_control(|d| d.paste_text(Some(pane), "sneaked in", true)));
    refused(d.for_control(|d| d.paste_text(Some(pane), "sneaked in", false)));
    refused(d.for_control(|d| d.send_keys(Some(pane), &[KeyEvent::plain(KeyCode::Enter)])));
    for command in ["paste", "send-prefix", "snippet.run say"] {
        h.desktop.focus_pane(Some(pane)).expect("the pane");
        assert_eq!(h.asked_to_run(command), Err(REFUSED.into()), "{command}");
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn an_agent_cannot_type_into_it() {
    let mut h = Harness::new().await;
    let shell = h.focused();
    let agy = h.opened().await;
    assert_eq!(
        h.file("args"),
        "[agent]\n[external]\n[--account]\n[default]\n[antigravity]\n"
    );
    an_agent_tries(&mut h, agy);
    // Nor with a command that failed; and it is not said to be there.
    h.a_command_fails(shell);
    h.desktop.focus_pane(Some(shell)).expect("the shell");
    assert_eq!(h.asked_to_run("pane.ask-agent"), Err(REFUSED.into()));
    let screen = h.screen();
    assert!(!screen.contains("is in antigravity's prompt"), "{screen}");
    // The user can.
    assert_eq!(h.got_until(agy, "hello").await, "hello");
}

/// Typed in a shell it has no window that TermOS knows of. (Linux: the others
/// name a script after its shell.)
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "current_thread")]
async fn nor_into_one_that_was_typed_in_a_shell() {
    let mut h = Harness::new().await;
    stand_in(h.dir.path(), "agy");
    let pane = h.focused();
    // Before it runs there the shell takes what it gets.
    let sent = h
        .desktop
        .for_control(|d| d.send_text(None, "echo fi''ne\r"));
    assert_eq!(sent, Ok(Ok(())));
    h.wait_for("the shell's output", |s, _| s.contains("fine"))
        .await;
    h.type_text("./agy\n");
    h.wait_for("the stand-in", |s, _| s.contains("ready")).await;
    an_agent_tries(&mut h, pane);
    assert_eq!(h.got_until(pane, "hello").await, "hello");
}

/// Not a test: [`nor_into_one_typed_on_any_system`] starts this program with
/// it, as `agy`. It starts one more, called `termos`, as Google's program does
/// with TermOS's MCP server, and both stay until their input ends.
#[test]
#[ignore = "another test starts it"]
fn stands_in_for_agy() {
    let me = std::env::current_exe().expect("a program");
    let called = |name: &str| me.file_stem() == Some(name.as_ref());
    if !called("agy") && !called("termos") {
        return;
    }
    let below = called("agy").then(|| {
        std::process::Command::new(me.with_file_name(format!("termos{EXE}")))
            .args(STANDS_IN)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .expect("the other one")
    });
    if below.is_some() {
        // TermOS may know the programs as they were 30 ms ago, and this one
        // was a copy of the shell before.
        std::thread::sleep(Duration::from_millis(50));
        println!("it is ready");
    }
    let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
}

const EXE: &str = std::env::consts::EXE_SUFFIX;
const STANDS_IN: [&str; 4] = ["stands_in_for_agy", "--exact", "--ignored", "--nocapture"];

/// On Windows the system does not say who has the terminal, and what was
/// started last is a program of Google's program's.
#[tokio::test(flavor = "current_thread")]
async fn nor_into_one_typed_on_any_system() {
    let mut h = Harness::new().await;
    let me = std::env::current_exe().expect("a program");
    for name in ["agy", "termos"] {
        let to = h.dir.path().join("fix").join(format!("{name}{EXE}"));
        std::fs::copy(&me, to).expect("a copy");
    }
    let pane = h.focused();
    let to = std::path::Path::new("fix").join(format!("agy{EXE}"));
    let to = std::path::Path::new(".").join(to);
    h.type_text(&format!("{} {}\n", to.display(), STANDS_IN.join(" ")));
    h.wait_for("the program", |s, _| s.contains("it is ready"))
        .await;
    an_agent_tries(&mut h, pane);
    // Who has it started again with the session gets it as it opens: what
    // was behind its name can be a message.
    let saved = h.desktop.snapshot().panes.remove(0);
    if cfg!(target_os = "linux") {
        assert_eq!(saved.program.as_deref(), Some("agy"));
    }
    let argv = saved.argv.unwrap_or_default();
    assert!(!argv.iter().any(|a| a == STANDS_IN[0]), "{argv:?}");
}

/// TermOS's own program, which starts `agy` below it and stays.
#[cfg(target_os = "linux")]
fn starts_agy(h: &Harness) {
    stand_in(h.dir.path(), "agy");
    for name in ["tos", "termos"] {
        script(
            &h.dir.path().join(name),
            "#!/bin/sh\n\"${0%/*}/agy\"\necho it ended\n",
        );
    }
}

/// Another agent may run it for a task of its own. Its window stays its window.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "current_thread")]
async fn another_agent_that_uses_it_still_takes_messages() {
    let mut h = Harness::new().await;
    starts_agy(&h);
    h.run("agent.external gemini");
    h.wait_for("the stand-in", |s, _| s.contains("ready")).await;
    let pane = h.focused();
    let sent = h.desktop.for_control(|d| d.send_text(Some(pane), "for it"));
    assert_eq!(sent, Ok(Ok(())));
}

/// `tos agent external antigravity` in a shell, as TermOS's own texts have it,
/// and an agent of the user's config with that program: TermOS has the
/// terminal there, and Google's program is below it.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "current_thread")]
async fn nor_into_one_that_termos_started() {
    for typed in [true, false] {
        let mut h = Harness::new().await;
        starts_agy(&h);
        if typed {
            h.type_text("./tos agent external antigravity\n");
        } else {
            h.run("agent.external mine");
        }
        h.wait_for("the stand-in", |s, _| s.contains("ready")).await;
        let pane = h.focused();
        an_agent_tries(&mut h, pane);
        // It says how it stands, and the list has its name.
        h.prints(pane, "\x1b]7501;state=working\x07");
        let who = if typed { "antigravity" } else { "mine" };
        assert_eq!(h.rows()[0].who, who);
        assert_eq!(h.got_until(pane, "hello").await, "hello", "{typed}");
    }
}

/// One on another machine is known by what it says of itself.
#[tokio::test(flavor = "current_thread")]
async fn nor_into_one_that_says_its_name() {
    let mut h = Harness::new().await;
    let pane = h.focused();
    if cfg!(unix) {
        // With the shell in front it would be over.
        h.type_text("sleep 600\n");
        h.wait_for("a program", |s, _| s.contains("0:sleep")).await;
    }
    h.prints(pane, "\x1b]7501;state=working:app=somebody\x07");
    let sent = h.desktop.for_control(|d| d.send_text(None, " "));
    assert_eq!(sent, Ok(Ok(())), "others take it");
    h.prints(pane, "\x1b]7501;state=working:app=antigravity\x07");
    an_agent_tries(&mut h, pane);
    // It ends, and the prompt is there again. That it failed stays marked.
    h.prints(pane, "\x1b]7501;state=error:app=antigravity\x07");
    h.run("pane.split-right");
    an_agent_tries(&mut h, pane);
    h.run("pane.focus-right");
    h.prints(pane, "\x1b]133;D;1\x07\x1b]133;A\x07$ ");
    let sent = h.desktop.for_control(|d| d.send_text(Some(pane), " "));
    assert_eq!(sent, Ok(Ok(())));
}

/// Keys for several panes are the user's choice: what they type for a shell
/// would else be a message to it, Enter and all.
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn an_agent_cannot_tie_it_to_another_pane() {
    let mut h = Harness::new().await;
    let shell = h.focused();
    h.run("pane.split-right");
    let agy = h.opened().await;
    assert_eq!(h.asked_to_run("pane.sync"), Err(REFUSED.into()));
    assert_eq!(h.asked_to_run("workspace.sync"), Ok(()));
    h.desktop.focus_pane(Some(shell)).expect("the shell");
    h.type_text("a");
    assert_eq!(h.got_until(agy, "b").await, "b");
    // The two shells were tied, and are not any more.
    assert_eq!(h.asked_to_run("workspace.sync"), Ok(()));
    h.run("workspace.sync");
    h.desktop.focus_pane(Some(shell)).expect("the shell");
    h.type_text("c");
    assert_eq!(h.got_until(agy, "d").await, "bcd", "the user did it");
}

/// Its prompt is not ready for a text at the start, and nothing says when it
/// is: the user pastes it.
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn a_first_message_goes_to_the_clipboard() {
    let notice = "on the clipboard, C-b ] pastes it: only you type into Antigravity CLI";
    // From the start page, from a review whose worktree has no agent, and with
    // the task of a new worktree.
    for from in ["c", "w", ""] {
        let mut h = Harness::new().await;
        if from.is_empty() {
            h.run("worktree.start fix");
        } else {
            h.run("start.open");
            h.type_text(from);
        }
        let screen = h.wait_for("the stand-in", |s, _| s.contains("ready")).await;
        assert!(screen.contains(notice), "{from:?}: {screen}");
        assert!(!screen.contains("the agent starts with"), "{screen}");
        assert_eq!(h.copied().as_deref(), Some(TEXT), "{from:?}");
        let args = h.file("args");
        assert!(
            args.ends_with("[antigravity]\n") && !args.contains("wrong"),
            "{from:?}: {args}"
        );
        // The window it came from has gone.
        let agy = h.focused();
        assert_eq!(h.got_until(agy, "x").await, "x", "{from:?}");
        // They paste it with that key.
        h.run("paste");
        let got = h.got_until(agy, "!").await;
        assert_eq!(
            got,
            format!("x\x1b[200~{}\x1b[201~!", TEXT.replace('\n', "\r")),
            "{from:?}"
        );
    }
}

/// A worktree can have something of its own to say, at the same time.
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn where_the_task_is_stays_said() {
    let mut h = Harness::new().await;
    h.run("worktree.start noted");
    let screen = h.screen();
    assert!(screen.contains("C-b ] pastes it"), "{screen}");
    assert!(screen.contains("its servers were not started"), "{screen}");
}

/// "Ask" and "Start" in the menus lead there too.
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn a_question_can_open_it() {
    let mut h = Harness::new().await;
    let shell = h.focused();
    h.a_command_fails(shell);
    h.run("pane.ask-agent");
    let screen = h.screen();
    assert!(screen.contains("Ask Antigravity CLI"), "{screen}");
    h.type_text("\n");
    h.wait_for("the stand-in", |s, _| s.contains("ready")).await;
    let copied = h.copied().expect("copied");
    assert!(copied.contains("    make test\n"), "{copied}");
    assert!(!h.file("args").contains("make"));
}

/// What the user sends there from another window is for them to look at, and
/// to send. What another agent's hooks said there before changes nothing.
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn what_the_user_asks_is_pasted_and_not_sent() {
    let mut h = Harness::new().await;
    let shell = h.focused();
    let agy = h.opened().await;
    // As if it could be told: "it takes messages now".
    h.hook(agy, EventKind::Started);
    h.hook(agy, EventKind::Done);

    // Nothing is typed there yet: into others the review would be sent.
    h.run("start.open");
    h.type_text("s");
    let screen = h.screen();
    assert!(screen.contains("then press Enter"), "{screen}");
    let review = TEXT.replace('\n', "\r");
    let got = h.got_until(agy, "1").await;
    assert_eq!(got, format!("\x1b[200~{review}\x1b[201~1"));

    h.a_command_fails(shell);
    h.desktop.focus_pane(Some(shell)).expect("the shell");
    h.run("pane.ask-agent");
    let got = h.got_until(agy, "2").await;
    let asked = got.split_once("~1").expect("after the review").1;
    assert!(
        asked.starts_with("\x1b[200~")
            && asked.contains("make test")
            && asked.ends_with("\x1b[201~2"),
        "pasted, not sent: {got:?}"
    );

    // A saved command that presses Enter elsewhere.
    h.run("snippet.run say");
    let screen = h.screen();
    assert!(screen.contains("press Enter yourself"), "{screen}");
    let got = h.got_until(agy, "3").await;
    assert!(
        got.ends_with("2\x1b[200~no-such-program it\x1b[201~3"),
        "{got:?}"
    );
    // It does in the shell.
    h.desktop.focus_pane(Some(shell)).expect("the shell");
    h.run("snippet.run say");
    h.wait_for("the shell's answer", |s, _| s.contains("not found"))
        .await;
}

/// A row can still be the one of an agent that was there before: its Stop
/// presses Esc.
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn stop_does_not_reach_it() {
    let mut h = Harness::new().await;
    let agy = h.opened().await;
    h.hook(agy, EventKind::Started);
    h.hook(agy, EventKind::Working);
    let row = h.rows()[0].clone();
    assert!(row.who == "claude" && row.can_stop, "{row:?}");
    assert_eq!(h.agents.stop(row.key), Ok(()));
    assert_eq!(h.desktop.take_answers(), [Err(REFUSED.to_owned())]);
    assert_eq!(h.got_until(agy, "x").await, "x");
}

/// `review.send` is the menu's, and who has allowed it to agents gets no
/// further: the review stays open, with its comments.
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn a_review_that_is_not_sent_stays() {
    let mut h = Harness::new().await;
    let one = h.opened().await;
    let two = h.opened().await;
    h.run("start.open");
    let review = h.focused();
    h.type_text("s");
    let screen = h.screen();
    assert!(
        screen.contains("Which agent gets the comments?"),
        "{screen}"
    );
    let send = format!("review.send {} {}", review.0, one.0);
    assert_eq!(h.asked_to_run(&send), Err(REFUSED.into()));
    assert!(h.desktop.pane(review).is_some());
    // The menu goes, and the keys come to the other window.
    h.desktop
        .handle_client(C, ClientMsg::Key(KeyEvent::plain(KeyCode::Esc)));
    assert_eq!(h.got_until(two, "x").await, "x");
}

#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn it_cannot_be_swapped() {
    let mut h = Harness::new().await;
    let agy = h.opened().await;
    h.run("agent.swap default");
    let screen = h.screen();
    assert!(
        screen.contains("Antigravity CLI has one account"),
        "{screen}"
    );
    assert_eq!(h.got_until(agy, "x").await, "x", "the same window");
    assert_eq!(h.file("args").matches("[external]").count(), 1);
}

/// It asks the terminal first, and then says how it stands (OSC 7501). No
/// hook of TermOS's is there.
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn its_own_reports_put_it_in_the_list() {
    let mut h = Harness::new().await;
    let agy = h.opened().await;
    h.prints(agy, "\x1b]7501;state=working\x07");
    let rows = h.rows();
    let [row] = &rows[..] else {
        panic!("one agent: {rows:?}");
    };
    assert_eq!(
        (row.who.as_str(), row.state),
        ("antigravity", State::WORKING)
    );
    assert!(!row.can_stop, "Esc there is the user's");
    h.prints(agy, "\x1b]7501;state=blocked:kind=permission\x07");
    assert_eq!(h.rows()[0].state, State::Asks);
}
