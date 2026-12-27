// SPDX-License-Identifier: GPL-3.0-or-later
//! A window that makes room for another (D-153): the start page for the agent
//! that was chosen there, an agent without a provider for the start page.

mod common;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use termos_core::app::{App, AppEffect, LaunchContext, LaunchKind, Launcher};
use termos_core::config::Config;
use termos_core::ids::{ClientId, PaneId};
use termos_core::input::{KeyCode, KeyEvent, Mods, MouseButton, MouseEvent, MouseKind};
use termos_core::paths::Paths;
use termos_core::proto::{ClientMsg, PROTOCOL_VERSION, ServerMsg};
use termos_render::caps::Caps;
use termos_render::grid::Grid;
use termos_shell::{Desktop, DesktopOptions};
use termos_term::pty::PtyEvent;
use tokio::sync::mpsc;

const C: ClientId = ClientId(1);
const COLS: u16 = 100;
const ROWS: u16 = 30;

/// Every window that was opened, with what it was given.
type Opened = Arc<Mutex<Vec<String>>>;

struct Windows(Opened);

/// A window whose keys say what is to come in its place.
struct Window {
    what: String,
    opened: Opened,
}

impl App for Window {
    fn title(&self) -> String {
        self.what.clone()
    }
    fn reopen(&self) -> Option<String> {
        (self.what == "Start").then(|| "start.open".into())
    }
    fn unsent(&self) -> Option<String> {
        (self.what == "Start").then(|| "why?".into())
    }
    fn first_message(&mut self, text: &str) {
        let said = format!("{} hears {text}", self.what);
        self.opened.lock().expect("lock").push(said);
    }
    fn handle_key(&mut self, key: KeyEvent) -> AppEffect {
        let command = match key.code {
            KeyCode::Char('a') => "agent.with lab org/fixture model",
            KeyCode::Char('s') => "start.open",
            KeyCode::Char('o') => "agent.open mine",
            KeyCode::Char('c') => "agent.external claude",
            KeyCode::Char('f') => "agent.with fails",
            KeyCode::Char('x') => "session.quit",
            KeyCode::Char('u') => return AppEffect::OpenUrl("https://example.com/keys".into()),
            _ => return AppEffect::None,
        };
        AppEffect::Instead {
            command: command.into(),
            dir: Some(std::env::temp_dir()),
            first: Some("why?".into()),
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

impl Launcher for Windows {
    fn open(
        &self,
        kind: LaunchKind,
        arg: &str,
        ctx: &LaunchContext<'_>,
    ) -> Result<Box<dyn App>, String> {
        if arg == "fails" {
            return Err("there is no such provider".into());
        }
        let here = ctx.cwd == Some(std::env::temp_dir().as_path());
        let mut said = self.0.lock().expect("lock");
        said.push(format!("{kind:?} {arg:?} there: {here}"));
        Ok(Box::new(Window {
            what: format!("{kind:?}"),
            opened: Arc::clone(&self.0),
        }))
    }
}

struct Harness {
    desktop: Desktop,
    opened: Opened,
    _pty_rx: mpsc::Receiver<PtyEvent>,
    dir: tempfile::TempDir,
}

fn options(dir: &std::path::Path, opened: &Opened, exe: PathBuf) -> DesktopOptions {
    let paths = Paths {
        config_dir: dir.join("config"),
        state_dir: dir.join("state"),
        runtime_dir: dir.join("run"),
        data_dir: dir.join("data"),
    };
    DesktopOptions {
        browser: true,
        clipboard: termos_core::clipboard::ClipboardHistory::shared(50),
        agents: termos_core::agents::Agents::default(),
        termos_exe: Some(exe),
        session_name: "test".into(),
        config_path: paths.config_file(),
        paths,
        env_shell: None,
        pane_ids: termos_core::ids::PaneIds::new(),
        pane_env: common::pane_env(),
        cwd: Some(dir.to_owned()),
        launcher: Some(Arc::new(Windows(Arc::clone(opened)))),
        server_socket: None,
        power: false,
    }
}

impl Harness {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = dir.path().join("config");
        std::fs::create_dir_all(&config).expect("mkdir");
        let text = format!(
            "{}[tutorial]\nshow-on-first-run = false\n[status]\nclock = false\n[ui]\nanimations = false\nstart = \"terminal\"\nsplash = false\n",
            common::shell_config()
        );
        let file = config.join("config.toml");
        std::fs::write(&file, text).expect("write");
        let (tx, pty_rx) = mpsc::channel(1024);
        let opened = Opened::default();
        // What an agent CLI's window runs: a stand-in that says how.
        let exe = if cfg!(windows) {
            PathBuf::from("hostname")
        } else {
            dir.path().join("termos")
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let said = dir.path().join("said");
            let script = format!(
                "#!/bin/sh\npwd > '{0}'\nfor a in \"$@\"; do echo \"[$a]\" >> '{0}'; done\necho ends >> '{0}'\nexec sleep 30\n",
                said.display()
            );
            std::fs::write(&exe, script).expect("write");
            std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        }
        let opts = options(dir.path(), &opened, exe);
        let config = Config::load(&file).expect("valid test config");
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
        Self {
            desktop,
            opened,
            _pty_rx: pty_rx,
            dir,
        }
    }

    fn run(&mut self, command: &str) -> PaneId {
        self.desktop
            .run_as(Some(C), command.parse().expect("a command"));
        self.focused()
    }

    fn focused(&self) -> PaneId {
        self.desktop.focused().expect("a pane")
    }

    /// A key, and the pane that is in front then.
    fn key(&mut self, c: char) -> PaneId {
        self.desktop
            .handle_client(C, ClientMsg::Key(KeyEvent::ch(c)));
        self.focused()
    }

    fn opened(&self) -> Vec<String> {
        std::mem::take(&mut *self.opened.lock().expect("lock"))
    }

    fn panes(&self) -> Vec<PaneId> {
        self.desktop.session().active().panes()
    }

    fn rect(&self, pane: PaneId) -> Option<termos_render::grid::Rect> {
        self.desktop.session().active().float_rect(pane)
    }

    fn screen(&mut self) -> String {
        let mut grid = Grid::new(COLS, ROWS);
        self.desktop.render(C, &mut grid);
        grid.to_text()
    }
}

#[tokio::test(flavor = "current_thread")]
async fn one_window_comes_in_the_place_of_another() {
    let mut h = Harness::new();
    let shell = h.focused();
    let agent = h.run("agent.open");
    assert_eq!(h.opened(), ["Agent \"\" there: false"]);
    let rect = h.rect(agent).expect("a floating window");
    let start = h.key('s');
    assert_ne!(start, agent);
    assert_eq!(h.panes(), [shell, start]);
    assert_eq!(h.rect(start), Some(rect));
    assert!(h.desktop.pane(agent).is_none());
    assert_eq!(h.opened(), ["Start \"\" there: true", "Start hears why?"]);
    // The model's name can have spaces, as whatever the command names.
    h.key('a');
    let said = "AgentWith \"lab org/fixture model\" there: true";
    assert_eq!(h.opened(), [said, "AgentWith hears why?"]);
    let profile = h.key('o');
    assert_eq!(
        h.opened(),
        ["Agent \"mine\" there: true", "Agent hears why?"]
    );
    assert_eq!(h.rect(profile), Some(rect));
    // As a tile, it keeps its place among the others.
    h.run("pane.float");
    h.run("pane.focus-left");
    let below = h.run("pane.split-down");
    h.desktop.focus_pane(Some(profile)).expect("focus");
    let before = h.panes();
    let again = h.key('s');
    let want: Vec<PaneId> = before
        .iter()
        .map(|p| if *p == profile { again } else { *p })
        .collect();
    assert_eq!(h.panes(), want);
    assert!(h.rect(again).is_none() && h.desktop.pane(below).is_some());
}

/// What cannot be opened does not take the window along, nor what is typed
/// in it.
#[tokio::test(flavor = "current_thread")]
async fn a_window_stays_when_the_other_cannot_be_opened() {
    let mut h = Harness::new();
    let window = h.run("start.open");
    assert_eq!(h.key('f'), window);
    assert!(h.screen().contains("there is no such provider"));
    // Not a way to run just any command.
    assert_eq!(h.key('x'), window);
    assert!(h.screen().contains("does not open in a window"));
}

/// The message for an agent is not lost with the window, and is not called
/// something else.
#[tokio::test(flavor = "current_thread")]
async fn a_message_that_was_not_sent_is_kept() {
    let mut h = Harness::new();
    h.run("start.open");
    h.run("pane.kill");
    let screen = h.screen();
    assert!(
        screen.contains("not sent: what you wrote is on the clipboard"),
        "{screen}"
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn an_agent_cli_comes_in_a_windows_place() {
    use std::time::{Duration, Instant};
    let mut h = Harness::new();
    let window = h.run("start.open");
    let rect = h.rect(window);
    let cli = h.key('c');
    assert_eq!(h.rect(cli), rect);
    assert!(h.desktop.pane(window).is_none());
    let file = h.dir.path().join("said");
    let until = Instant::now() + Duration::from_secs(20);
    let said = loop {
        let said = std::fs::read_to_string(&file).unwrap_or_default();
        if said.ends_with("ends\n") {
            break said;
        }
        assert!(Instant::now() < until, "{said:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let here = std::env::temp_dir().canonicalize().expect("a folder");
    assert_eq!(
        said,
        format!(
            "{}\n[agent]\n[external]\n[claude]\n[why?]\nends\n",
            here.display()
        )
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_web_address_opens_where_the_user_is() {
    let mut h = Harness::new();
    h.run("start.open");
    h.key('u');
    let sent = h.desktop.take_outbox();
    assert!(
        sent.iter().any(
            |(_, m)| matches!(m, ServerMsg::Open { url } if url == "https://example.com/keys")
        ),
        "{sent:?}"
    );
}

/// The way there: the menu, and a session that comes back.
#[tokio::test(flavor = "current_thread")]
async fn the_start_page_is_in_the_menu_and_comes_back() {
    let mut h = Harness::new();
    h.run("menu");
    let menu = h.screen();
    let (y, line) = menu
        .lines()
        .enumerate()
        .find(|(_, l)| l.contains("AI agents"))
        .unwrap_or_else(|| panic!("{menu}"));
    let x = line[..line.find("AI agents").expect("there")]
        .chars()
        .count();
    let (x, y) = (u16::try_from(x), u16::try_from(y));
    for kind in [
        MouseKind::Down(MouseButton::Left),
        MouseKind::Up(MouseButton::Left),
    ] {
        let event = MouseEvent {
            kind,
            x: x.expect("narrow"),
            y: y.expect("short"),
            mods: Mods::empty(),
        };
        h.desktop.handle_client(C, ClientMsg::Mouse(event));
    }
    let menu = h.screen();
    assert!(menu.contains("Get started"), "{menu}");
    let mut h = Harness::new();
    h.run("start.open");
    let snap = h.desktop.snapshot();
    let (tx, _rx) = mpsc::channel(1024);
    let opened = Opened::default();
    let opts = options(h.dir.path(), &opened, "true".into());
    let config = Config::load(&opts.config_path).expect("config");
    let (restored, _) = Desktop::from_snapshot(opts, config, tx, &snap).expect("restores");
    assert_eq!(restored.session().all_panes().len(), 2);
    assert_eq!(opened.lock().expect("lock").len(), 1);
}
