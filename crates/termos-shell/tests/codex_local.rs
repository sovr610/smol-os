// SPDX-License-Identifier: GPL-3.0-or-later
//! Codex CLI on a model on this computer (D-160), as the desktop opens it: the
//! model stands in the place of an account, and nothing that is for accounts
//! happens to it.

// There no script stands in for `termos`: how it was started is not seen.
#![cfg_attr(windows, allow(dead_code))]

mod common;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
#[cfg(unix)]
use std::time::{Duration, Instant};

use termos_core::app::{AccountInfo, App, AppEffect, LaunchContext, LaunchKind, Launcher};
use termos_core::config::Config;
use termos_core::ids::{ClientId, PaneId};
use termos_core::input::{KeyCode, KeyEvent, Mods, MouseButton, MouseEvent, MouseKind};
use termos_core::paths::Paths;
use termos_core::proto::{ClientMsg, PROTOCOL_VERSION};
use termos_render::caps::Caps;
use termos_render::grid::Grid;
use termos_shell::attention::{AgentEvent, EventKind};
use termos_shell::{Desktop, DesktopOptions};
use termos_term::pty::PtyEvent;
use tokio::sync::mpsc;

const C: ClientId = ClientId(1);
const COLS: u16 = 160;
const ROWS: u16 = 40;

/// What to expect is said while the window opens.
const SLOW: &str = "first answer can take minutes";

/// The models of this computer, and the windows that were opened.
#[derive(Default)]
struct Computer {
    models: Vec<&'static str>,
    opened: Mutex<Vec<String>>,
}

/// The start page, on which a model has been chosen: any key takes it.
struct Page;

impl App for Page {
    fn title(&self) -> String {
        "AI: get started".into()
    }
    fn handle_key(&mut self, _: KeyEvent) -> AppEffect {
        AppEffect::Instead {
            command: "agent.external codex@local:org/b".into(),
            dir: None,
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

impl Launcher for Computer {
    fn open(
        &self,
        kind: LaunchKind,
        arg: &str,
        _: &LaunchContext<'_>,
    ) -> Result<Box<dyn App>, String> {
        let mut opened = self.opened.lock().expect("lock");
        opened.push(format!("{kind:?} {arg}"));
        Ok(Box::new(Page))
    }
    fn accounts(&self, _: &LaunchContext<'_>) -> Vec<AccountInfo> {
        let one = |name: &str| AccountInfo {
            cli: "codex".into(),
            cli_title: "Codex CLI".into(),
            name: name.into(),
            title: name.into(),
            active: name == "default",
            installed: true,
        };
        vec![one("default"), one("work")]
    }
    fn local_models(&self, _: &LaunchContext<'_>) -> Vec<String> {
        self.models.iter().map(|m| (*m).to_owned()).collect()
    }
}

struct Harness {
    desktop: Desktop,
    computer: Arc<Computer>,
    pty_rx: mpsc::Receiver<PtyEvent>,
    exe: PathBuf,
    dir: tempfile::TempDir,
}

fn options(dir: &Path, computer: &Arc<Computer>, exe: PathBuf) -> DesktopOptions {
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
        launcher: Some(Arc::clone(computer) as Arc<dyn Launcher>),
        server_socket: None,
        power: false,
    }
}

/// What an agent CLI's window runs in the place of `termos`: it writes down
/// how it was started, and stays.
fn stand_in(dir: &Path) -> PathBuf {
    if cfg!(windows) {
        return "hostname".into();
    }
    let exe = dir.join("termos");
    let body = format!(
        "#!/bin/sh\necho \"$*\" >> '{}/said'\nexec sleep 60\n",
        dir.display()
    );
    // Written by another process: one that a test starts meanwhile could hold
    // it open.
    let made = std::process::Command::new("/bin/sh")
        .args([
            "-c",
            "printf '%s' \"$2\" > \"$1\" && chmod 755 \"$1\"",
            "sh",
        ])
        .arg(&exe)
        .arg(body)
        .status();
    assert!(made.expect("sh").success());
    exe
}

impl Harness {
    fn new(models: &[&'static str]) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = dir.path().join("config");
        std::fs::create_dir_all(&config).expect("mkdir");
        let text = format!(
            "{}[tutorial]\nshow-on-first-run = false\n[status]\nclock = false\n[ui]\nanimations = false\nstart = \"terminal\"\nsplash = false\n",
            common::shell_config()
        );
        let file = config.join("config.toml");
        std::fs::write(&file, text).expect("write");
        let computer = Arc::new(Computer {
            models: models.to_vec(),
            ..Computer::default()
        });
        let (tx, pty_rx) = mpsc::channel(1024);
        let exe = stand_in(dir.path());
        let opts = options(dir.path(), &computer, exe.clone());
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
            computer,
            pty_rx,
            exe,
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

    fn account(&self, pane: PaneId) -> Option<String> {
        let agent = self.desktop.pane(pane)?.agent.as_ref()?;
        assert_eq!(agent.preset, "codex");
        agent.account.clone()
    }

    fn title(&self, pane: PaneId) -> String {
        self.desktop.pane(pane).expect("a pane").title.clone()
    }

    fn opened(&self) -> Vec<String> {
        std::mem::take(&mut *self.computer.opened.lock().expect("lock"))
    }

    fn screen(&mut self) -> String {
        let mut grid = Grid::new(COLS, ROWS);
        self.desktop.render(C, &mut grid);
        grid.to_text()
    }

    /// How `termos` was started, once it was `times` times.
    #[cfg(unix)]
    async fn started(&mut self, times: usize) -> Vec<String> {
        let until = Instant::now() + Duration::from_secs(30);
        loop {
            let said = std::fs::read_to_string(self.dir.path().join("said")).unwrap_or_default();
            if said.lines().count() >= times {
                return said.lines().map(str::to_owned).collect();
            }
            assert!(Instant::now() < until, "{said:?}");
            let next = tokio::time::timeout(Duration::from_millis(50), self.pty_rx.recv());
            if let Ok(Some(ev)) = next.await {
                self.desktop.on_pty(ev);
            }
        }
    }

    /// The menu of the focused window.
    fn menu(&mut self) -> String {
        let pane = self.focused();
        let active = self.desktop.session().active();
        let at = active.float_rect(pane).expect("a floating window");
        let (x, y) = (at.x + at.w / 2, at.y + at.h / 2);
        for kind in [
            MouseKind::Down(MouseButton::Right),
            MouseKind::Up(MouseButton::Right),
        ] {
            let mods = Mods::empty();
            let event = MouseEvent { kind, x, y, mods };
            self.desktop.handle_client(C, ClientMsg::Mouse(event));
        }
        self.screen()
    }
}

#[tokio::test(flavor = "current_thread")]
async fn one_model_is_taken() {
    let mut h = Harness::new(&["org/only-GGUF:q4"]);
    for command in ["agent.codex-local", "agent.external codex@local:"] {
        let window = h.run(command);
        let account = h.account(window);
        assert_eq!(account.as_deref(), Some("local:org/only-GGUF:q4"));
        assert_eq!(h.title(window), "agent: codex (org/only-GGUF:q4)");
    }
    assert!(h.opened().is_empty());
    // Codex's window covers what `termos` prints before it.
    let screen = h.screen();
    assert!(screen.contains(SLOW), "{screen}");
    #[cfg(unix)]
    assert_eq!(
        h.started(2).await[1],
        "agent external --account local:org/only-GGUF:q4 codex"
    );
    // The account in use is another matter.
    let mut h = Harness::new(&["org/only-GGUF:q4"]);
    let window = h.run("agent.external codex");
    assert_eq!(h.account(window).as_deref(), Some("default"));
    assert_eq!(h.title(window), "agent: codex");
    let window = h.run("agent.external codex@work");
    assert_eq!(h.title(window), "agent: codex (work)");
    let screen = h.screen();
    assert!(!screen.contains(SLOW), "{screen}");
}

/// There the user chooses one, or gets one first.
#[tokio::test(flavor = "current_thread")]
async fn several_models_lead_to_the_page() {
    for models in [&[][..], &["org/a", "org/b"][..]] {
        let mut h = Harness::new(models);
        let page = h.run("agent.codex-local");
        assert_eq!(h.opened(), ["Start local"], "{models:?}");
        assert!(h.desktop.pane(page).expect("the page").agent.is_none());
        // What was chosen comes in its place, with what was typed before.
        h.desktop
            .handle_client(C, ClientMsg::Key(KeyEvent::ch('c')));
        let window = h.focused();
        assert!(h.desktop.pane(page).is_none());
        assert_eq!(h.account(window).as_deref(), Some("local:org/b"));
        assert_eq!(h.title(window), "agent: codex (org/b)");
        let screen = h.screen();
        assert!(screen.contains(SLOW), "{screen}");
        #[cfg(unix)]
        assert_eq!(
            h.started(1).await,
            ["agent external --account local:org/b codex why?"]
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_local_window_comes_back_with_its_model() {
    let mut h = Harness::new(&["org/a", "org/b"]);
    let window = h.run("agent.external codex@local:org/a");
    let event = |kind, account: &str| AgentEvent {
        pane: window.0,
        cli: "codex".into(),
        kind,
        message: String::new(),
        conversation: Some("conv-1".into()),
        account: Some(account.into()),
        cwd: None,
        said: None,
        pid: None,
        of_subagent: false,
        reminder: false,
    };
    let told = h
        .desktop
        .agent_event(event(EventKind::Started, "local:org/a"));
    told.expect("a pane");
    let snap = h.desktop.snapshot();
    let (tx, _rx) = mpsc::channel(1024);
    #[cfg(unix)]
    h.started(1).await;
    let opts = options(h.dir.path(), &h.computer, h.exe.clone());
    let config = Config::load(&opts.config_path).expect("config");
    let (restored, _) = Desktop::from_snapshot(opts, config, tx, &snap).expect("restores");
    let panes = restored.session().all_panes();
    let agents = panes
        .iter()
        .filter_map(|p| restored.pane(*p)?.agent.clone());
    let accounts: Vec<_> = agents.map(|a| (a.preset, a.account)).collect();
    assert_eq!(accounts, [("codex".into(), Some("local:org/a".into()))]);
    #[cfg(unix)]
    assert_eq!(
        h.started(2).await[1],
        "agent external --account local:org/a --resume --conversation conv-1 codex"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn no_continue_as_for_a_local_window() {
    let mut h = Harness::new(&["org/m"]);
    h.run("agent.external codex");
    let menu = h.menu();
    assert!(menu.contains("Continue as work"), "{menu}");
    let mut h = Harness::new(&["org/m"]);
    let window = h.run("agent.codex-local");
    let menu = h.menu();
    assert!(
        menu.contains("Rename") && !menu.contains("Continue as"),
        "{menu}"
    );
    // Nor by its name: the window stays as it is.
    let mut h = Harness::new(&["org/m"]);
    h.run("agent.codex-local");
    assert_eq!(h.run("agent.swap work"), window);
    let screen = h.screen();
    assert!(
        screen.contains("a conversation with a local model does not go on with an account"),
        "{screen}"
    );
}

/// Where the other agents are.
#[tokio::test(flavor = "current_thread")]
async fn the_menu_and_the_palette_have_it() {
    let mut h = Harness::new(&["org/m"]);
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
    assert!(menu.contains("Codex on a local model"), "{menu}");
    let mut h = Harness::new(&["org/m"]);
    h.run("palette");
    for c in "codex cli on a model".chars() {
        let key = ClientMsg::Key(KeyEvent::ch(c));
        h.desktop.handle_client(C, key);
    }
    let palette = h.screen();
    let label = "Codex CLI on a model on this computer, without an account";
    assert!(palette.contains(label), "{palette}");
    let enter = KeyEvent::plain(KeyCode::Enter);
    h.desktop.handle_client(C, ClientMsg::Key(enter));
    let account = h.account(h.focused());
    assert_eq!(account.as_deref(), Some("local:org/m"));
}
