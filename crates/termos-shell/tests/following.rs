// SPDX-License-Identifier: GPL-3.0-or-later
//! A pull request that is followed, on the desktop (D-157): its window is put
//! aside, and what others wrote is pasted into an agent's prompt, never sent.
#![cfg(unix)]

mod common;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use termos_core::app::{App, AppEffect, LaunchContext, LaunchKind, Launcher};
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
const TEXT: &str = "others wrote\nthis";

/// What happened to the windows made up here.
#[derive(Default)]
struct Seen {
    /// Pasted into TermOS's own agent; `true`: and sent.
    typed: Mutex<Vec<(String, bool)>>,
    busy: AtomicBool,
    /// How often the review was told that its text is on its way.
    handed: Mutex<usize>,
}

/// A review whose `f` sends what others wrote, and `s` what the user did.
struct Review(PathBuf, Arc<Seen>);

impl App for Review {
    fn title(&self) -> String {
        "Review: proj".into()
    }
    fn reviews(&self) -> Option<PathBuf> {
        Some(self.0.clone())
    }
    fn handed_over(&mut self) {
        *self.1.handed.lock().expect("lock") += 1;
    }
    fn handle_key(&mut self, k: KeyEvent) -> AppEffect {
        match k.code {
            KeyCode::Char('f') => AppEffect::TellAgent {
                // Of a worktree, where an agent starts by itself otherwise.
                worktree: Some("fix".into()),
                dir: self.0.clone(),
                text: TEXT.into(),
                paste: true,
            },
            KeyCode::Char('s') => AppEffect::TellAgent {
                worktree: Some("fix".into()),
                dir: self.0.clone(),
                text: "mine".into(),
                paste: false,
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

struct OwnAgent(PathBuf, Arc<Seen>);

impl App for OwnAgent {
    fn title(&self) -> String {
        "Agent".into()
    }
    fn works_in(&self) -> Option<PathBuf> {
        Some(self.0.clone())
    }
    fn busy(&self) -> bool {
        self.1.busy.load(Relaxed)
    }
    fn handle_paste(&mut self, text: &str) -> AppEffect {
        self.1
            .typed
            .lock()
            .expect("lock")
            .push((text.into(), false));
        AppEffect::Redraw
    }
    fn handle_key(&mut self, k: KeyEvent) -> AppEffect {
        if k.code == KeyCode::Enter
            && let Some(t) = self.1.typed.lock().expect("lock").last_mut()
        {
            t.1 = true;
        }
        AppEffect::Redraw
    }
    fn render(
        &mut self,
        _: ratatui_core::layout::Rect,
        _: &mut ratatui_core::buffer::Buffer,
        _: &termos_render::theme::Theme,
    ) {
    }
}

struct Windows(PathBuf, Arc<Seen>);

impl Launcher for Windows {
    fn open(
        &self,
        kind: LaunchKind,
        _: &str,
        _: &LaunchContext<'_>,
    ) -> Result<Box<dyn App>, String> {
        let (dir, seen) = (self.0.clone(), Arc::clone(&self.1));
        Ok(match kind {
            LaunchKind::Agent => Box::new(OwnAgent(dir, seen)),
            _ => Box::new(Review(dir, seen)),
        })
    }
}

struct Harness {
    desktop: Desktop,
    pty_rx: mpsc::Receiver<PtyEvent>,
    grid: Grid,
    dir: tempfile::TempDir,
    outbox: Vec<ServerMsg>,
    seen: Arc<Seen>,
}

impl Harness {
    /// A desktop beside the project `proj`, whose `termos` is this script.
    fn new(termos: &str) -> Self {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().expect("tempdir");
        let at = |name: &str| dir.path().join(name);
        std::fs::create_dir_all(at("proj/.git")).expect("mkdir");
        let paths = Paths {
            config_dir: at("config"),
            state_dir: at("state"),
            runtime_dir: at("run"),
            data_dir: at("data"),
        };
        let exe = at("termos");
        std::fs::write(&exe, format!("#!/bin/sh\n{termos}\n")).expect("write");
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let text = format!(
            "{}[tutorial]\nshow-on-first-run = false\n[status]\nclock = false\n[ui]\nanimations = false\nstart = \"terminal\"\nsplash = false\n",
            common::shell_config()
        );
        let config = Config::parse(&text, &paths.config_file()).expect("config");
        let (tx, pty_rx) = mpsc::channel(1024);
        let mut pane_env = common::pane_env();
        pane_env.push(("HOME".into(), at("home").display().to_string()));
        let seen = Arc::<Seen>::default();
        let opts = DesktopOptions {
            browser: true,
            clipboard: termos_core::clipboard::ClipboardHistory::shared(50),
            agents: termos_core::agents::Agents::default(),
            termos_exe: Some(exe),
            session_name: "test".into(),
            config_path: paths.config_file(),
            paths,
            env_shell: None,
            pane_ids: termos_core::ids::PaneIds::new(),
            pane_env,
            cwd: None,
            launcher: Some(Arc::new(Windows(at("proj"), Arc::clone(&seen)))),
            server_socket: None,
            power: false,
        };
        let mut desktop = Desktop::new(opts, config, tx, 100, 30).expect("desktop starts");
        let hello = ClientMsg::Hello {
            version: PROTOCOL_VERSION,
            caps: Caps::default(),
            cols: 100,
            rows: 30,
        };
        desktop.handle_client(C, hello);
        Self {
            desktop,
            pty_rx,
            grid: Grid::new(100, 30),
            dir,
            outbox: Vec::new(),
            seen,
        }
    }

    fn proj(&self) -> PathBuf {
        self.dir.path().join("proj")
    }

    fn run(&mut self, command: &str) {
        self.desktop.run(command.parse().expect("a command"));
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
        let sent = self.desktop.take_outbox().into_iter().map(|(_, m)| m);
        self.outbox.extend(sent);
        self.grid.to_text()
    }

    async fn wait_for(&mut self, what: &str, ok: impl Fn(&str, &Desktop) -> bool) {
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            let screen = self.screen();
            if ok(&screen, &self.desktop) {
                return;
            }
            assert!(Instant::now() < end, "no {what} on\n{screen}");
            let more = tokio::time::timeout(Duration::from_millis(50), self.pty_rx.recv());
            if let Ok(Some(e)) = more.await {
                self.desktop.on_pty(e);
            }
        }
    }

    fn focused(&self) -> PaneId {
        self.desktop.focused().expect("a pane")
    }

    fn aside(&self) -> Vec<PaneId> {
        self.desktop.session().active().minimized()
    }

    fn event(&mut self, pane: PaneId, kind: EventKind) {
        let event = AgentEvent {
            pane: pane.0,
            cli: "claude".into(),
            kind,
            message: String::new(),
            conversation: None,
            account: None,
            cwd: None,
            said: None,
            pid: None,
            of_subagent: false,
            reminder: false,
        };
        self.desktop.agent_event(event).expect("a pane");
    }

    /// Opens the review and sends from it.
    fn send(&mut self) -> PaneId {
        self.run("review.open");
        let window = self.focused();
        self.type_text("f");
        window
    }

    fn copied(&self) -> usize {
        let is = |m: &&ServerMsg| matches!(m, ServerMsg::Clipboard(t) if t == TEXT);
        self.outbox.iter().filter(is).count()
    }
}

fn read(file: &Path) -> String {
    std::fs::read_to_string(file).unwrap_or_default()
}

/// It takes neither room nor the focus, and is there when it is asked for.
#[tokio::test]
async fn the_follower_opens_put_aside() {
    let mut h = Harness::new(
        "pwd > ../started; echo \"$*\" >> ../started; until [ -e ../end ]; do sleep 0.05; done; exit 1",
    );
    h.wait_for("a prompt", |s, _| common::has_prompt(s)).await;
    let shell = h.focused();
    let splits = h.desktop.session().active().layout.panes().len();
    let proj = h.proj();
    h.run(&format!("review.follow {}", proj.display()));
    assert_eq!(h.focused(), shell, "the user goes on where they are");
    let [window] = h.aside()[..] else {
        panic!("one window, put aside: {:?}", h.aside());
    };
    assert_eq!(h.desktop.session().active().layout.panes().len(), splits);
    let started = h.dir.path().join("started");
    let args = format!("\npr follow --window {}\n", proj.display());
    h.wait_for("the program", |_, _| read(&started).ends_with(&args))
        .await;
    // Not in the checkout, which could not be put away then on Windows.
    let state = h.dir.path().join("state").canonicalize().expect("there");
    let pwd = read(&started);
    let pwd = Path::new(pwd.lines().next().expect("its folder"));
    assert_eq!(pwd.canonicalize().expect("there"), state);

    // It would come back as a shell in TermOS's own folder, under its name.
    let saved = h.desktop.snapshot().panes;
    assert!(saved.iter().any(|p| p.id == shell.0));
    assert!(saved.iter().all(|p| p.id != window.0));

    // Again, from a folder inside: the same one, in front.
    std::fs::create_dir(proj.join("src")).expect("mkdir");
    h.run(&format!("review.follow {}", proj.join("src").display()));
    assert_eq!((h.focused(), h.aside()), (window, Vec::new()));
    assert!(h.screen().contains("PR proj"));

    // It ends by itself, and has said why.
    std::fs::write(h.dir.path().join("end"), "").expect("write");
    h.wait_for("its end", |_, d| d.session().find(window).is_none())
        .await;
    let screen = h.screen();
    assert!(!screen.contains("exited with status"), "{screen}");
    assert_eq!(h.focused(), shell);
}

/// The Enter after others' words is the user's, whatever the agent does.
#[tokio::test]
async fn what_others_wrote_is_pasted_and_never_sent() {
    let mut h = Harness::new("exit 0");
    h.wait_for("a prompt", |s, _| common::has_prompt(s)).await;
    let shell = h.focused();
    let handed = |h: &Harness| *h.seen.handed.lock().expect("lock");

    // Nobody works there. A new agent would send it at once, so none starts,
    // also not where TermOS starts one for the user's own comments.
    let window = h.send();
    let screen = h.screen();
    assert!(
        screen.contains("on the clipboard: no agent works here"),
        "{screen}"
    );
    assert_eq!((h.focused(), h.copied(), handed(&h)), (window, 1, 1));
    h.run("pane.kill");

    // TermOS's own agent, ready and at work.
    h.run("agent.open");
    let agent = h.focused();
    for busy in [false, true] {
        h.seen.busy.store(busy, Relaxed);
        let window = h.send();
        let screen = h.screen();
        assert!(
            screen.contains("press Enter in Agent's prompt to send it"),
            "{screen}"
        );
        let last = h.seen.typed.lock().expect("lock").last().cloned();
        assert_eq!(last, Some((TEXT.to_owned(), false)), "busy: {busy}");
        assert_eq!(h.focused(), agent);
        assert!(h.desktop.session().find(window).is_none());
    }
    assert_eq!((h.copied(), handed(&h)), (3, 3));
    h.run("pane.kill");

    // One in a shell, whose turn is over: the user's own comments would be
    // sent there.
    h.desktop.focus_pane(Some(shell)).expect("focus");
    let heard = h.proj().join("heard");
    h.type_text(&format!(
        "cd '{}' && stty raw -echo && printf '\\033[?2004hrea''dy' && exec cat > heard\n",
        h.proj().display()
    ));
    h.wait_for("the stand-in", |s, _| {
        s.contains("ready") && s.contains(":cat*")
    })
    .await;
    h.event(shell, EventKind::Started);
    h.event(shell, EventKind::Working);
    h.event(shell, EventKind::Done);
    h.send();
    let pasted = "\x1b[200~others wrote\rthis\x1b[201~";
    h.wait_for("the text", |_, _| read(&heard) == pasted).await;
    assert!(
        h.screen()
            .contains("press Enter in claude's prompt to send it")
    );
    // The user's own comments are sent at once where the prompt is empty. The
    // Enter after them would send this too.
    h.run("review.open");
    h.type_text("s");
    // What is typed next comes right after them: no Enter was between.
    h.type_text("x");
    let all = format!("{pasted}\x1b[200~mine\x1b[201~x");
    h.wait_for("the key", |_, _| read(&heard) == all).await;

    // It asks something: nothing gets there, and nothing is called sent.
    h.event(shell, EventKind::NeedsYou);
    let window = h.send();
    assert!(h.screen().contains("answer claude first"));
    assert!(h.desktop.session().find(window).is_some());
    assert_eq!((h.copied(), handed(&h)), (4, 5));
    assert_eq!(read(&heard), all);
}

/// With several agents the user picks one of them. The way that starts a new
/// one does not start one with others' words.
#[tokio::test]
async fn no_agent_is_started_with_what_others_wrote() {
    let mut h = Harness::new("echo started >> ../agent");
    h.wait_for("a prompt", |s, _| common::has_prompt(s)).await;
    h.run("agent.open");
    h.run("agent.open");
    let window = h.send();
    let screen = h.screen();
    assert!(
        screen.contains("Which agent gets the comments?") && !screen.contains("Start "),
        "{screen}"
    );
    h.run(&format!("review.send {} claude", window.0));
    let screen = h.screen();
    assert!(screen.contains("on the clipboard"), "{screen}");
    assert!(h.desktop.session().find(window).is_some());
    assert_eq!(h.copied(), 1);
    assert!(h.seen.typed.lock().expect("lock").is_empty());
}
