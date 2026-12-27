// SPDX-License-Identifier: GPL-3.0-or-later
//! What programs in panes say of themselves (OSC 7501): the list of agents
//! and the tabs, together with what an agent's hooks say, how it ends, and
//! how often the user is called.

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use termos_core::agents::{Agents, Asks, Key, Kind, Note, Place, Row, State};
use termos_core::config::Config;
use termos_core::ids::{ClientId, PaneId};
use termos_core::input::KeyEvent;
use termos_core::paths::Paths;
use termos_core::proto::{ClientMsg, PROTOCOL_VERSION, ServerMsg};
use termos_render::caps::Caps;
use termos_render::grid::Grid;
use termos_shell::attention::{AgentEvent, EventKind, Need};
use termos_shell::{Desktop, DesktopOptions};
use termos_term::pty::PtyEvent;
use tokio::sync::mpsc;

const C: ClientId = ClientId(1);
const COLS: u16 = 100;
const ROWS: u16 = 30;

struct Harness {
    desktop: Desktop,
    agents: Agents,
    pane: PaneId,
    pty_rx: mpsc::Receiver<PtyEvent>,
    grid: Grid,
    outbox: Vec<ServerMsg>,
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
            "{}[tutorial]\nshow-on-first-run = false\n[status]\nclock = false\n[ui]\nanimations = false\nstart = \"terminal\"\nsplash = false\n[notifications]\nlong-command = 1\n",
            common::shell_config()
        );
        std::fs::write(paths.config_file(), &text).expect("write config");
        let config = Config::load(&paths.config_file()).expect("valid test config");
        let (tx, pty_rx) = mpsc::channel(1024);
        let agents = Agents::default();
        let opts = DesktopOptions {
            browser: true,
            clipboard: termos_core::clipboard::ClipboardHistory::shared(50),
            agents: agents.clone(),
            termos_exe: None,
            session_name: "test".into(),
            config_path: paths.config_file(),
            paths,
            env_shell: None,
            pane_ids: termos_core::ids::PaneIds::new(),
            pane_env: common::pane_env(),
            cwd: Some(dir.path().to_owned()),
            launcher: None,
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
        let pane = desktop.focused().expect("a pane");
        let mut h = Self {
            desktop,
            agents,
            pane,
            pty_rx,
            grid: Grid::new(COLS, ROWS),
            outbox: Vec::new(),
            _dir: dir,
        };
        h.wait_for("a prompt", |s, _| common::has_prompt(s)).await;
        h
    }

    /// What the server does after each turn of its loop.
    fn turn(&mut self) -> String {
        self.desktop.list_agents();
        self.outbox
            .extend(self.desktop.take_outbox().into_iter().map(|(_, m)| m));
        self.desktop.render(C, &mut self.grid);
        self.grid.to_text()
    }

    async fn wait_for(&mut self, what: &str, pred: impl Fn(&str, &Desktop) -> bool) -> String {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let screen = self.turn();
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

    fn prints(&mut self, text: &str) {
        let bytes = text.as_bytes().to_vec();
        self.desktop.on_pty(PtyEvent::Output(self.pane, bytes));
    }

    /// The pane's program reports.
    fn says(&mut self, report: &str) {
        self.prints(&format!("\x1b]7501;{report}\x07"));
    }

    fn hook(&mut self, kind: EventKind, message: &str) {
        self.desktop
            .agent_event(AgentEvent {
                pane: self.pane.0,
                cli: "claude".into(),
                kind,
                message: message.into(),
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

    fn run(&mut self, command: &str) {
        self.desktop
            .run_as(Some(C), command.parse().expect("a command"));
    }

    fn key(&mut self, k: KeyEvent) {
        self.desktop.handle_client(C, ClientMsg::Key(k));
    }

    fn type_line(&mut self, line: &str) {
        for c in line.chars() {
            self.key(KeyEvent::ch(c));
        }
        self.key(KeyEvent::plain(termos_core::input::KeyCode::Enter));
    }

    /// Has a program in front: the shell in front would say that the one that
    /// reports is gone. (Windows cannot tell.)
    async fn busy(&mut self) {
        if cfg!(unix) {
            self.type_line("sleep 600");
            self.wait_for("a program", |s, _| s.contains("0:sleep"))
                .await;
        }
    }

    fn rows(&mut self) -> Arc<[Row]> {
        self.desktop.list_agents();
        self.agents.rows()
    }

    fn state(&mut self) -> State {
        let rows = self.rows();
        assert_eq!(rows.len(), 1, "{rows:?}");
        rows[0].state
    }

    fn need(&self) -> Option<Need> {
        self.desktop.waiting().first().map(|(_, a)| a.need)
    }

    /// The status line.
    fn tabs(&mut self) -> String {
        let screen = self.turn();
        screen.lines().last().unwrap_or_default().to_owned()
    }

    /// The system notifications since the last call.
    fn called(&mut self) -> Vec<String> {
        let sent = self.desktop.take_outbox().into_iter().map(|(_, m)| m);
        std::mem::take(&mut self.outbox)
            .into_iter()
            .chain(sent)
            .filter_map(|m| match m {
                ServerMsg::Notify { title, body } => Some(format!("{title}|{body}")),
                _ => None,
            })
            .collect()
    }
}

const WORKING: State = State::WORKING;

/// `msg=` for a text.
fn msg(text: &str) -> String {
    use base64::Engine as _;
    let text = base64::engine::general_purpose::STANDARD.encode(text);
    format!("msg={text}")
}

/// An agent on another machine: no hook of its tells anything here.
#[tokio::test(flavor = "current_thread")]
async fn without_hooks_a_program_speaks_for_itself() {
    let mut h = Harness::new().await;
    h.busy().await;
    assert!(h.rows().is_empty());
    h.says(&format!(
        "state=working:app=claude-code:progress=7:{}",
        msg("Reading a.rs")
    ));
    let rows = h.rows();
    let r = &rows[0];
    assert_eq!(
        (r.who.as_str(), r.state),
        ("claude-code", State::Working { progress: Some(7) })
    );
    assert_eq!(r.note.as_ref().map(Note::text), Some("Reading a.rs"));
    assert_eq!((h.need(), h.called().len()), (None, 0));
    assert!(h.tabs().contains("\u{22ef}7%"), "{}", h.tabs());
    let (key, since) = (r.key, r.since);
    h.says("state=working:app=claude-code:progress=8");
    let rows = h.rows();
    assert_eq!((rows[0].key, rows[0].since), (key, since), "the same work");

    // It calls in another way, too.
    h.prints("\x1b]9;Look here\x07");
    assert_eq!((h.state(), h.called().len()), (State::Asks, 1));
    h.key(KeyEvent::ch(' '));
    assert!(matches!(h.state(), State::Working { .. }));
    // The folder is the one of this machine until it says it is on another.
    h.prints("\x1b]7;file:///w/app\x07");
    let folder = |h: &mut Harness| h.rows()[0].folder.clone();
    assert_eq!(folder(&mut h), Some("/w/app".into()));
    h.prints("\x1b]7;file://elsewhere.example/srv\x07");
    assert_eq!(folder(&mut h), None);

    // It asks: as loud as an agent here.
    h.says(&format!(
        "state=blocked:app=claude-code:kind=permission:{}",
        msg("Run curl -H 'Authorization: Bearer abcdefghijklmnop1234'?")
    ));
    let rows = h.rows();
    let q = rows[0].question.clone().expect("a question");
    assert_eq!((rows[0].state, q.kind()), (State::Asks, Asks::Permission));
    assert!(!q.can_answer(), "only there");
    assert!(q.text().starts_with("Run curl") && !q.text().contains("abcdefgh"));
    assert_eq!(h.need(), Some(Need::You));
    let called = h.called();
    assert_eq!(called.len(), 1);
    assert!(
        called[0].starts_with("claude-code needs you|Run curl")
            && called[0].contains("(0:")
            && !called[0].contains("abcdefgh"),
        "{called:?}"
    );
    assert!(h.tabs().contains('\u{25cf}'));
    // Looking around takes the mark away, not the question; the program says
    // when it goes on.
    h.key(KeyEvent::ch('y'));
    assert_eq!((h.need(), h.state()), (None, State::Asks));
    h.says("state=working:app=claude-code");
    assert_eq!(h.state(), WORKING);
    assert!(h.rows()[0].question.is_none());

    // Finished where the user does not look: quiet, and once.
    h.run("workspace.new");
    for _ in 0..2 {
        h.says("state=done:app=claude-code");
    }
    assert_eq!(h.need(), Some(Need::Done));
    assert_eq!(h.state(), State::Finished { seen: false });
    assert!(h.called().is_empty());
    h.run("workspace.select 0");
    h.turn();
    assert_eq!(h.state(), State::Finished { seen: true });
    h.says("state=clear");
    assert!(h.rows().is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn a_script_that_fails_says_so() {
    let mut h = Harness::new().await;
    h.run("workspace.new");
    use base64::Engine as _;
    let title = base64::engine::general_purpose::STANDARD.encode("Deploy");
    h.says(&format!(
        "state=error:app=ship:title={title}:{}",
        msg("no route")
    ));
    assert_eq!((h.need(), h.state()), (Some(Need::Failed), State::Failed));
    assert_eq!(h.rows()[0].who, "ship");
    let called = h.called();
    assert_eq!(called.len(), 1);
    assert!(
        called[0].starts_with("ship failed|in 0:") && called[0].ends_with(": Deploy: no route"),
        "{called:?}"
    );
    // Its command's end is no second news, also when it ran for long.
    h.prints("\x1b]133;A\x07$ \x1b]133;B\x07deploy\r\n\x1b]133;C\x07");
    h.says("state=working");
    tokio::time::sleep(Duration::from_millis(1100)).await;
    h.says(&format!("state=error:{}", msg("no route")));
    h.called();
    h.prints("\x1b]133;D;1\x07\x1b]133;A\x07$ ");
    assert!(h.called().is_empty());
    // It stands until the user has looked, then it is gone.
    assert_eq!((h.need(), h.state()), (Some(Need::Failed), State::Failed));
    h.run("workspace.select 0");
    h.turn();
    assert!(h.rows().is_empty());
}

/// Two sources in one pane: the hooks know when a turn is over, and either
/// can say that the user is needed.
#[tokio::test(flavor = "current_thread")]
async fn hooks_and_reports_together() {
    let mut h = Harness::new().await;
    h.run("workspace.new");
    h.hook(EventKind::Started, "");
    h.hook(EventKind::Working, "");
    let since = h.rows()[0].since;
    h.says(&format!("state=working:progress=40:{}", msg("Editing")));
    let rows = h.rows();
    assert_eq!(rows[0].who, "claude");
    assert_eq!(rows[0].state, State::Working { progress: Some(40) });
    assert_eq!(rows[0].since, since, "the turn began with the hook");

    // One question, one toast, and the hook's words for it.
    h.says(&format!("state=blocked:kind=permission:{}", msg("Bash")));
    h.hook(EventKind::NeedsYou, "wants to use Bash: ls");
    assert_eq!(h.called().len(), 1);
    assert_eq!(h.desktop.waiting()[0].1.message, "wants to use Bash: ls");
    let rows = h.rows();
    let q = rows[0].question.as_ref().expect("a question");
    assert_eq!(q.text(), "wants to use Bash: ls");
    // Answered with the mouse, which no hook tells: it works on.
    h.says("state=working");
    assert_eq!((h.state(), h.need()), (WORKING, None));
    // The hook first, and Codex, which says no words.
    h.hook(EventKind::NeedsYou, "wants to use Edit");
    h.says("state=blocked");
    let called = h.called();
    assert_eq!(called.len(), 1);
    assert!(called[0].starts_with("claude needs you|wants to use Edit"));
    assert_eq!(h.desktop.waiting()[0].1.message, "wants to use Edit");
    h.says("state=working");

    // The turn is over, and a command it started runs on.
    h.hook(EventKind::Done, "All done. (1 command still runs)");
    h.says(&format!("state=working:{}", msg("1 command still runs")));
    assert_eq!(h.state(), State::Finished { seen: false });
    assert_eq!(h.need(), Some(Need::Done));
    assert!(!h.desktop.agent_works(), "no reason to stay awake");
    // Stopped with Esc: Codex's hooks do not say it, Codex does.
    h.hook(EventKind::Working, "");
    h.says("state=working");
    assert!(h.desktop.agent_works());
    h.says("state=idle");
    assert_eq!(h.state(), State::Idle);
    assert!(!h.desktop.agent_works());
    // The word of before the prompt does not end the new turn.
    h.hook(EventKind::Working, "");
    assert_eq!(h.state(), WORKING);
}

/// A quick answer, or a slow machine: the question and that the program goes on
/// are read at once.
#[tokio::test(flavor = "current_thread")]
async fn a_question_and_its_end_can_come_in_one_piece() {
    let mut h = Harness::new().await;
    h.hook(EventKind::Working, "");
    h.says("state=working");
    h.hook(EventKind::NeedsYou, "wants to use Bash");
    let (asks, works) = ("\x1b]7501;state=blocked\x07", "\x1b]7501;state=working\x07");
    h.prints(&format!("{asks}{works}{asks}"));
    assert_eq!((h.state(), h.need()), (State::Asks, Some(Need::You)));
    h.says("state=working");
    h.hook(EventKind::NeedsYou, "wants to use Edit");
    h.prints(&format!("{asks}{works}"));
    assert_eq!((h.state(), h.need()), (WORKING, None));
}

/// A failure that both tell is one, whoever is first, and as loud as the hook
/// says it.
#[tokio::test(flavor = "current_thread")]
async fn a_failure_that_both_tell_is_one() {
    for hook_first in [false, true] {
        let mut h = Harness::new().await;
        h.hook(EventKind::Working, "");
        h.says("state=working");
        if hook_first {
            h.hook(EventKind::Failed, "stopped: signed out");
        }
        h.says("state=error");
        if !hook_first {
            h.hook(EventKind::Failed, "stopped: signed out");
        }
        assert_eq!(h.called().len(), 1, "{hook_first}");
        assert_eq!((h.need(), h.state()), (Some(Need::You), State::Failed));
        assert_eq!(h.desktop.waiting()[0].1.message, "stopped: signed out");
    }
}

/// The same goes for the end of a turn, which is quiet.
#[tokio::test(flavor = "current_thread")]
async fn an_end_that_both_tell_is_one() {
    for hook_first in [false, true] {
        let mut h = Harness::new().await;
        h.run("workspace.new");
        h.hook(EventKind::Working, "");
        h.says("state=working");
        if hook_first {
            h.hook(EventKind::Done, "All done.");
        }
        h.says("state=done");
        if !hook_first {
            h.hook(EventKind::Done, "All done.");
        }
        assert_eq!(h.need(), Some(Need::Done));
        assert_eq!(h.state(), State::Finished { seen: false });
        assert!(h.called().is_empty());
        h.run("notifications");
        let center = h.turn();
        let told = center.matches("finished").count();
        assert_eq!(told, 1, "{hook_first}:\n{center}");
    }
}

/// `claude -p` says goodbye as soon as its turn is over: what it has finished,
/// or failed at, stays on its tab until the user has looked.
#[tokio::test(flavor = "current_thread")]
async fn an_agent_that_has_said_goodbye_has_finished_all_the_same() {
    for reports in [false, true] {
        for (kind, need) in [
            (EventKind::Done, Some(Need::Done)),
            (EventKind::Failed, Some(Need::You)),
            (EventKind::NeedsYou, None),
            (EventKind::Idle, None),
        ] {
            let mut h = Harness::new().await;
            h.busy().await;
            h.run("workspace.new");
            h.hook(EventKind::Working, "");
            if reports {
                h.says("state=working");
            }
            h.hook(kind, "All of it");
            h.hook(EventKind::Ended, "");
            if reports {
                h.says("state=clear");
            }
            h.turn();
            assert_eq!(h.need(), need, "{kind:?}, {reports}");
            h.prints("\x1b]133;A\x07$ ");
            assert_eq!(h.need(), need, "{kind:?}, {reports}");
        }
    }
    // What it called for in another way goes with it.
    let mut h = Harness::new().await;
    h.busy().await;
    h.hook(EventKind::Done, "All of it");
    h.prints("\x1b]9;Waiting for you\x07");
    assert_eq!(h.need(), Some(Need::You));
    h.hook(EventKind::Ended, "");
    assert_eq!(h.need(), None);
}

/// The tab and the list say the same of one agent, whichever of the two
/// sources is behind.
#[tokio::test(flavor = "current_thread")]
async fn the_tab_and_the_list_agree() {
    let mut h = Harness::new().await;
    h.run("workspace.new");
    h.hook(EventKind::Working, "");
    // A part of its work asks, or failed, when the turn is over.
    h.says("state=blocked:id=tests");
    h.hook(EventKind::Done, "All done.");
    assert_eq!((h.need(), h.state()), (Some(Need::You), State::Asks));
    h.says("state=error:id=tests");
    h.hook(EventKind::Done, "All done.");
    let done = State::Finished { seen: false };
    assert_eq!((h.need(), h.state()), (Some(Need::Done), done));
    h.says("state=clear");
    // It is started anew, and nothing said that the one before was gone.
    h.hook(EventKind::NeedsYou, "wants to use Bash");
    h.hook(EventKind::Started, "");
    assert_eq!((h.need(), h.state()), (None, WORKING));
    // It calls in a way that has no question: what it said is there.
    h.prints("\x1b]9;Look here\x07");
    assert_eq!((h.need(), h.state()), (Some(Need::You), State::Asks));
    let rows = h.rows();
    assert_eq!(rows[0].note.as_ref().map(Note::text), Some("Look here"));
}

/// Codex's hooks tell of no failure.
#[tokio::test(flavor = "current_thread")]
async fn a_failure_that_no_hook_tells_is_seen() {
    let mut h = Harness::new().await;
    h.run("workspace.new");
    h.hook(EventKind::Working, "");
    h.says("state=error");
    assert_eq!((h.need(), h.state()), (Some(Need::Failed), State::Failed));
    // A new turn.
    h.hook(EventKind::Working, "");
    h.says("state=working");
    assert_eq!((h.need(), h.state()), (None, WORKING));
}

#[tokio::test(flavor = "current_thread")]
async fn a_prompt_a_reset_and_its_own_word_end_what_was_said() {
    let mut h = Harness::new().await;
    h.busy().await;
    h.run("workspace.new");
    for (state, stays) in [
        ("idle", false),
        ("working", false),
        ("blocked", false),
        ("done", true),
        ("error", true),
    ] {
        h.says(&format!("state={state}"));
        // The alternate screen and a soft reset are no end.
        h.prints("\x1b[?1049h\x1b[?1049l\x1b[!p\x1b]133;D\x07");
        assert_eq!(h.rows().len(), 1, "{state}");
        h.prints("\x1b]133;A\x07$ ");
        assert_eq!(!h.rows().is_empty(), stays, "{state} after a prompt");
        assert_eq!(h.need().is_some(), stays, "{state}");
        h.says(&format!("state={state}"));
        h.prints("\x1bc");
        assert!(h.rows().is_empty(), "{state} after a reset");
        assert_eq!(h.need(), None, "{state}");
    }
    // An agent that prints a prompt's mark itself says all of it again.
    h.says("state=working:app=claude-code");
    h.prints("\x1b]133;A;redraw=0\x07\x1b]7501;state=working:app=claude-code\x07");
    assert_eq!(h.state(), WORKING);
    // A part of its work has no word of its own, unless it needs the user.
    h.says("state=blocked:id=tests/unit");
    assert_eq!(h.state(), State::Asks);
    assert_eq!(h.rows()[0].who, "claude-code");
    h.says("state=clear:id=tests");
    assert_eq!(h.state(), WORKING);
}

/// A program asks first, and takes the answer to what it asks last (DA1) for
/// the end of the answers.
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn a_program_that_asks_hears_that_its_status_is_read() {
    let mut h = Harness::new().await;
    // 80 and 11 bytes.
    let line = "stty raw -echo; printf '\\033]7501;?\\033\\\\\\033[c'; head -c 91 | cat -v; stty sane; echo";
    h.type_line(line);
    h.wait_for("both answers", |s, _| {
        let all: String = s.lines().map(str::trim_end).collect();
        all.contains(
            "^[]7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth^[\\^[[?62;4;22c",
        )
    })
    .await;
}

/// `sh` marks no prompt: with the shell in front again the program is gone,
/// killed perhaps.
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn a_program_that_ends_without_a_word_is_gone() {
    let mut h = Harness::new().await;
    let line = "sh -c 'printf \"\\033]7501;state=blocked:app=far\\007\"; sleep 1'";
    h.type_line(line);
    h.wait_for("its question", |_, d| !d.waiting().is_empty())
        .await;
    assert_eq!(h.rows()[0].who, "far");
    h.wait_for("its end", |_, d| d.waiting().is_empty()).await;
    assert!(h.rows().is_empty());
}

/// Also one that is gone before TermOS has read what it said, or said it in
/// the shell itself: gone with the next output that says nothing.
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn a_word_in_passing_does_not_stay() {
    let mut h = Harness::new().await;
    // Long enough for a look at who is in front, which macOS uses again for a
    // second.
    let line = "printf '\\033]7501;state=working\\007'; sleep 1.5; echo";
    h.type_line(line);
    let at_work = |d: &Desktop| d.pane_infos()[0].status.is_some();
    h.wait_for("its word", |_, d| at_work(d)).await;
    h.wait_for("its end", |_, d| !at_work(d)).await;
}

/// A program in the place of the shell is not taken for one.
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn a_program_in_the_shells_place_goes_on() {
    let mut h = Harness::new().await;
    h.type_line("exec sleep 600");
    h.wait_for("sleep in front", |s, _| s.contains("0:sleep"))
        .await;
    h.says("state=blocked");
    h.prints("Really?");
    assert_eq!(h.state(), State::Asks);
    // Nor one whose hooks speak.
    h.says("state=clear");
    h.hook(EventKind::Working, "");
    h.prints("Reading a.rs");
    assert_eq!(h.state(), WORKING);
}

/// A pane whose program says that it waits for the user takes no text that
/// comes from the socket either.
#[tokio::test(flavor = "current_thread")]
async fn only_the_user_types_into_a_program_that_asks() {
    let mut h = Harness::new().await;
    // An agent was here before.
    h.hook(EventKind::Started, "");
    h.hook(EventKind::Ended, "");
    h.says("state=blocked:app=far");
    let pane = h.pane;
    let why = h
        .desktop
        .for_control(|d| d.send_text(Some(pane), "y\r"))
        .expect_err("refused");
    assert!(
        why.contains("far in 0:") && why.contains("only the user answers"),
        "{why}"
    );
    // Also after the user's first key, and until it goes on.
    h.key(KeyEvent::ch('y'));
    let sent = h.desktop.for_control(|d| d.send_text(Some(pane), "y"));
    assert!(sent.is_err());
    h.says("state=working:app=far");
    let sent = h.desktop.for_control(|d| d.send_text(Some(pane), "y"));
    assert!(matches!(sent, Ok(Ok(()))), "{sent:?}");
}

/// Any program in the pane can say that it goes on. The question that the
/// agent's hooks told of has no answer that anybody saw then, and can still
/// stand on its screen: no script gives it, nor what is typed into several
/// panes.
#[tokio::test(flavor = "current_thread")]
async fn a_claim_lets_nobody_type_into_a_question() {
    let mut h = Harness::new().await;
    let pane = h.pane;
    let send = |h: &mut Harness| h.desktop.for_control(|d| d.send_text(Some(pane), "1"));
    h.hook(EventKind::Working, "");
    for end in ["state=working", "state=clear", "state=idle"] {
        h.hook(EventKind::NeedsYou, "wants to use Bash");
        assert!(send(&mut h).is_err());
        // Nor when it says so again, nor when both are read at once.
        for at_once in [false, false, true] {
            if at_once {
                h.prints(&format!("\x1b]7501;state=blocked\x07\x1b]7501;{end}\x07"));
            } else {
                h.says("state=blocked");
                h.says(end);
            }
            let why = send(&mut h).expect_err(end);
            assert!(why.contains("may still wait"), "{why}");
        }
        // Its hooks say that it goes on.
        h.hook(EventKind::Working, "");
        assert_eq!(send(&mut h), Ok(Ok(())));
    }
    h.hook(EventKind::NeedsYou, "wants to use Bash");
    h.prints("\x1b]7501;state=blocked\x07\x1b]7501;state=working\x07");
    let why = send(&mut h).expect_err("read at once");
    assert!(why.contains("may still wait"), "{why}");
    // The user was seen to answer, and it says that it goes on.
    let answers = |h: &mut Harness| {
        h.key(KeyEvent::ch('1'));
        assert!(send(h).is_err());
        h.says("state=blocked");
        h.says("state=working");
        assert_eq!(send(h), Ok(Ok(())));
    };
    h.hook(EventKind::NeedsYou, "wants to use Bash");
    answers(&mut h);
    h.hook(EventKind::NeedsYou, "wants to use Bash");
    h.says("state=blocked");
    h.says("state=working");
    answers(&mut h);

    h.run("pane.split-right");
    h.run("workspace.sync");
    h.hook(EventKind::NeedsYou, "wants to use Bash");
    h.says("state=blocked");
    h.says("state=working");
    let quiet = async |h: &mut Harness| {
        let time = Duration::from_millis(300);
        while let Ok(Some(ev)) = tokio::time::timeout(time, h.pty_rx.recv()).await {
            h.desktop.on_pty(ev);
        }
        h.desktop.read_pane(Some(pane), 50).expect("text")
    };
    let before = quiet(&mut h).await;
    h.type_line("echo both");
    h.wait_for("the other pane", |s, _| s.contains("both"))
        .await;
    assert_eq!(quiet(&mut h).await, before);
}

/// One toast for one question, and not one for each time a program changes
/// its mind; the last word is not lost.
#[tokio::test(flavor = "current_thread")]
async fn the_user_is_not_called_all_the_time() {
    let mut h = Harness::new().await;
    for n in 0..10 {
        h.says(&format!("state=blocked:{}", msg(&format!("Question {n}?"))));
        h.says("state=working");
    }
    assert_eq!(h.called().len(), 1);
    h.says(&format!("state=blocked:{}", msg("The last?")));
    assert!(h.called().is_empty(), "too soon");
    assert_eq!(h.need(), Some(Need::You), "the mark is there at once");
    let due = h.desktop.next_deadline().expect("it comes later");
    h.desktop.on_timer(due);
    let called = h.called();
    assert_eq!(called.len(), 1);
    assert!(called[0].contains("The last?"), "{called:?}");
    // Nothing is left to wake up for.
    h.desktop.on_timer(due + Duration::from_secs(60));
    assert_eq!(h.desktop.next_deadline(), None);
    // Answered before its time came: nothing to say any more.
    h.says("state=working");
    h.says(&format!("state=blocked:{}", msg("Another?")));
    h.says("state=working");
    assert_eq!(h.desktop.next_deadline(), None);
    assert!(h.called().is_empty());
}

/// A hidden program that tells of every step has the screen drawn for what it
/// changes there, and no more.
#[tokio::test(flavor = "current_thread")]
async fn a_flood_draws_only_what_changed() {
    let mut h = Harness::new().await;
    h.run("workspace.new");
    h.says("state=working:progress=1");
    h.turn();
    h.desktop.take_dirty();
    let same = "\x1b]7501;state=working:progress=1\x07".repeat(500);
    h.prints(&same);
    h.desktop.list_agents();
    assert!(!h.desktop.take_dirty(), "nothing new");
    h.prints(&"\x1b]7501;state=idle\x07\x1b]7501;state=working:progress=1\x07".repeat(500));
    h.desktop.list_agents();
    assert!(!h.desktop.take_dirty(), "as it was");
    h.says("state=working:progress=2");
    h.desktop.list_agents();
    assert!(h.desktop.take_dirty());
    // It waits for the next frame, like a flood of output.
    assert!(h.desktop.pending_output() >= termos_shell::server::SMALL_OUTPUT);
}

/// Tabs show who works, whoever says so: hooks, or the list where TermOS's own
/// agent and the harness are.
#[tokio::test(flavor = "current_thread")]
async fn who_works_is_seen_on_the_tab() {
    let mut h = Harness::new().await;
    let sign = '\u{22ef}';
    assert!(!h.tabs().contains(sign));
    h.desktop.take_dirty();
    h.hook(EventKind::Working, "");
    h.desktop.list_agents();
    assert!(
        h.desktop.take_dirty(),
        "drawn again, also when nothing else is"
    );
    assert!(h.tabs().contains(sign));
    h.hook(EventKind::Idle, "");
    assert!(!h.tabs().contains(sign));
    let seat = h.agents.seat();
    let progress = Some(60);
    let mut own = Row::new(
        Key::fresh(),
        Kind::Own,
        "termos",
        State::Working { progress },
        Instant::now(),
    );
    own.place = Some(Place {
        session: "test".into(),
        pane: h.pane,
    });
    seat.set(vec![own.clone()]);
    assert!(h.tabs().contains("\u{22ef}60%"), "{}", h.tabs());
    // Of two at once it does not say which is how far.
    h.run("pane.split-right");
    let second = h.desktop.focused().expect("the second pane");
    let first = std::mem::replace(&mut h.pane, second);
    h.says("state=working:progress=10");
    assert!(h.tabs().contains(sign) && !h.tabs().contains('%'));
    assert_ne!(first, second);
    // In another session it is no tab of this one.
    h.desktop.kill_pane(second);
    own.place = Some(Place {
        session: "other".into(),
        pane: first,
    });
    seat.set(vec![own]);
    assert!(!h.tabs().contains(sign));
}

/// Only an agent keeps the machine awake: a program that says "working" could
/// else do it for ever.
#[tokio::test(flavor = "current_thread")]
async fn only_an_agent_at_work_counts() {
    let mut h = Harness::new().await;
    h.says("state=working:app=claude");
    assert_eq!(h.state(), WORKING);
    assert!(!h.desktop.agent_works(), "it only calls itself so");
    h.hook(EventKind::Started, "");
    assert!(!h.desktop.agent_works());
    h.hook(EventKind::Working, "");
    assert!(h.desktop.agent_works());
    // One that waits for the user does not.
    h.says("state=blocked");
    assert!(!h.desktop.agent_works());
}

/// What a program says is no part of a saved session.
#[tokio::test(flavor = "current_thread")]
async fn nothing_of_it_is_saved() {
    let mut h = Harness::new().await;
    h.says(&format!("state=blocked:app=far:{}", msg("a secret plan")));
    let saved = serde_json::to_string(&h.desktop.snapshot()).expect("json");
    for word in ["secret plan", "blocked", "far"] {
        assert!(!saved.contains(word), "{word}: {saved}");
    }
}

/// A turn that failed is over, also where no hook says so (Codex): the word
/// before it does not come back once the user has seen the failure.
#[tokio::test(flavor = "current_thread")]
async fn a_failure_the_user_has_seen_is_no_work() {
    let mut h = Harness::new().await;
    h.hook(EventKind::Working, "");
    h.says("state=working");
    h.run("workspace.new");
    h.says("state=error");
    assert!(!h.desktop.agent_works());
    h.run("workspace.select 0");
    h.turn();
    assert_eq!((h.need(), h.state()), (None, State::Idle));
    assert!(!h.desktop.agent_works(), "nothing to stay awake for");
}

/// A part that failed is told, and the work goes on: once the user has seen
/// it, what the program says of itself counts again.
#[tokio::test(flavor = "current_thread")]
async fn a_failed_part_does_not_hide_the_work() {
    let mut h = Harness::new().await;
    h.run("workspace.new");
    h.says("state=working:progress=10");
    h.says("state=error:id=tests/unit");
    assert_eq!((h.need(), h.state()), (Some(Need::Failed), State::Failed));
    h.says("state=working:progress=20");
    assert_eq!(h.state(), State::Failed, "not seen yet");
    h.run("workspace.select 0");
    h.turn();
    assert_eq!(h.need(), None);
    assert_eq!(h.state(), State::Working { progress: Some(20) });
}

/// A part of the work asks when the rest is done and seen: with its answer
/// nothing is finished or failed anew.
#[tokio::test(flavor = "current_thread")]
async fn what_was_told_is_not_told_again() {
    for (end, seen) in [
        ("done", State::Finished { seen: true }),
        ("error", State::Idle),
    ] {
        let mut h = Harness::new().await;
        h.says(&format!("state={end}:app=far"));
        h.turn();
        assert_eq!((h.need(), h.state()), (None, seen), "{end}");
        h.run("workspace.new");
        h.says("state=blocked:id=task-1");
        assert_eq!(h.state(), State::Asks);
        h.called();
        h.says("state=working:id=task-1");
        assert_eq!((h.need(), h.state()), (None, seen), "{end}");
        assert!(h.called().is_empty());
        // One that ends while a part asks is news once that has its answer.
        h.says("state=blocked:id=task-1");
        h.says("state=working:app=far");
        h.says(&format!("state={end}:app=far"));
        h.says("state=working:id=task-1");
        assert!(h.need().is_some(), "{end}");
    }
}

/// Where hooks report, their open turn alone keeps the machine awake: a
/// command that an agent left running can go on for days.
#[tokio::test(flavor = "current_thread")]
async fn work_that_no_hook_knows_does_not_count() {
    let mut h = Harness::new().await;
    h.hook(EventKind::Started, "");
    h.says("state=working");
    assert_eq!(h.state(), WORKING);
    assert!(!h.desktop.agent_works());
}

/// The control socket hears no text of a program, also not as its name.
#[tokio::test(flavor = "current_thread")]
async fn a_title_is_no_name() {
    use base64::Engine as _;
    let mut h = Harness::new().await;
    let title = base64::engine::general_purpose::STANDARD.encode("Sell the farm");
    h.says(&format!("state=blocked:title={title}:{}", msg("Really?")));
    let row = h.rows()[0].clone();
    assert_eq!(
        row.question
            .as_ref()
            .map(|q| q.text().to_owned())
            .as_deref(),
        Some("Sell the farm: Really?")
    );
    let socket = row.for_socket(Instant::now()).to_string();
    assert!(!socket.contains("farm"), "{socket}");
}
