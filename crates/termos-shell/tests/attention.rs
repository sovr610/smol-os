// SPDX-License-Identifier: GPL-3.0-or-later
//! Agents that need you, and command blocks (D-115, D-116), on a real
//! desktop: real shells (bash, zsh and fish where installed) with TermOS's
//! integration, programs' notifications, agent hooks' events, the jump
//! to the waiting agent and agents saved for a restore.

mod common;

use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;
use std::time::{Duration, Instant};

use termos_core::config::Config;
use termos_core::ids::{ClientId, PaneId};
use termos_core::input::KeyEvent;
use termos_core::paths::Paths;
use termos_core::proto::{ClientMsg, ServerMsg};
use termos_render::caps::Caps;
use termos_render::grid::Grid;
use termos_shell::attention::{AgentEvent, EventKind};
use termos_shell::{Desktop, DesktopOptions};
#[cfg(unix)]
use termos_term::blocks::BlockState;
use termos_term::pty::PtyEvent;
use tokio::sync::mpsc;

const C: ClientId = ClientId(1);
const COLS: u16 = 100;
const ROWS: u16 = 30;

// Some parts are used by the Unix shells' tests only.
#[cfg_attr(windows, allow(dead_code))]
struct Harness {
    desktop: Desktop,
    opts: DesktopOptions,
    pty_rx: mpsc::Receiver<PtyEvent>,
    grid: Grid,
    dir: tempfile::TempDir,
    outbox: Vec<ServerMsg>,
}

impl Harness {
    /// A desktop whose panes run `shell` (default: the tests' shell)
    /// with `HOME` in a folder of its own, set up by `home`.
    fn new(shell: Option<&str>, extra: &str, home: impl FnOnce(&Path)) -> Self {
        Self::with_launcher(shell, extra, home, None)
    }

    fn with_launcher(
        shell: Option<&str>,
        extra: &str,
        home: impl FnOnce(&Path),
        launcher: Option<std::sync::Arc<dyn termos_core::app::Launcher>>,
    ) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = Paths {
            config_dir: dir.path().join("config"),
            state_dir: dir.path().join("state"),
            runtime_dir: dir.path().join("run"),
            data_dir: dir.path().join("data"),
        };
        let home_dir = dir.path().join("home");
        std::fs::create_dir_all(&home_dir).expect("mkdir");
        home(&home_dir);
        std::fs::create_dir_all(&paths.config_dir).expect("mkdir");
        let shell_line = match shell {
            Some(s) => format!("shell = {s:?}\n"),
            None => common::shell_config(),
        };
        let text = format!(
            "{shell_line}{extra}\n[tutorial]\nshow-on-first-run = false\n[status]\nclock = false\n[ui]\nanimations = false\nstart = \"terminal\"\nsplash = false\n"
        );
        std::fs::write(paths.config_file(), &text).expect("write config");
        let config = Config::load(&paths.config_file()).expect("valid test config");
        let (tx, pty_rx) = mpsc::channel(1024);
        let mut pane_env = common::pane_env();
        pane_env.push(("HOME".into(), home_dir.display().to_string()));
        // The shells' own settings come only from the test's home.
        pane_env.push((
            "XDG_CONFIG_HOME".into(),
            home_dir.join(".config").display().to_string(),
        ));
        let opts = DesktopOptions {
            browser: true,
            clipboard: termos_core::clipboard::ClipboardHistory::shared(50),
            agents: termos_core::agents::Agents::default(),
            termos_exe: None,
            session_name: "test".into(),
            config_path: paths.config_file(),
            paths,
            env_shell: None,
            pane_ids: termos_core::ids::PaneIds::new(),
            pane_env,
            cwd: None,
            launcher,
            server_socket: None,
            power: false,
        };
        let mut desktop =
            Desktop::new(opts.clone(), config, tx, COLS, ROWS).expect("desktop starts");
        desktop.handle_client(
            C,
            ClientMsg::Hello {
                version: termos_core::proto::PROTOCOL_VERSION,
                caps: Caps::default(),
                cols: COLS,
                rows: ROWS,
            },
        );
        Self {
            desktop,
            opts,
            pty_rx,
            grid: Grid::new(COLS, ROWS),
            dir,
            outbox: Vec::new(),
        }
    }

    fn type_text(&mut self, text: &str) {
        for c in text.chars() {
            let k = match c {
                '\n' => KeyEvent::plain(termos_core::input::KeyCode::Enter),
                c => KeyEvent::ch(c),
            };
            self.desktop.handle_client(C, ClientMsg::Key(k));
        }
    }

    #[cfg(unix)]
    fn key(&mut self, spec: &str) {
        self.desktop
            .handle_client(C, ClientMsg::Key(spec.parse().expect("key")));
    }

    fn screen(&mut self) -> String {
        self.desktop.render(C, &mut self.grid);
        self.outbox
            .extend(self.desktop.take_outbox().into_iter().map(|(_, m)| m));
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
            assert!(
                !left.is_zero(),
                "timed out waiting for {what}; screen:\n{screen}"
            );
            if let Ok(Some(ev)) =
                tokio::time::timeout(left.min(Duration::from_millis(200)), self.pty_rx.recv()).await
            {
                self.desktop.on_pty(ev);
            }
        }
    }

    fn pane(&self) -> PaneId {
        self.desktop.session().active().panes()[0]
    }

    fn event(&mut self, pane: PaneId, kind: EventKind, message: &str) {
        self.desktop
            .agent_event(AgentEvent {
                pane: pane.0,
                cli: "claude".into(),
                kind,
                message: message.into(),
                conversation: Some("conv-1".into()),
                account: Some("work".into()),
                cwd: None,
                said: None,
                pid: None,
                of_subagent: false,
                reminder: false,
            })
            .expect("a pane");
    }
}

/// `name`'s path when installed. CI names the shells that must be
/// (`TERMOS_REQUIRE_SHELLS=bash,zsh,fish`): there a missing one fails.
#[cfg(unix)]
fn installed(name: &str) -> Option<PathBuf> {
    let found = std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join(name))
        .find(|p| p.is_file());
    let required = std::env::var("TERMOS_REQUIRE_SHELLS")
        .is_ok_and(|v| v.split(',').any(|s| s.trim() == name));
    assert!(
        found.is_some() || !required,
        "{name} must be installed here"
    );
    found
}

/// Runs two commands in `shell` and reads them back as blocks.
#[cfg(unix)]
async fn marks_commands(shell: &Path, home: impl FnOnce(&Path), prompt: &str) {
    let mut h = Harness::new(Some(&shell.display().to_string()), "", home);
    // Root's prompts end in `#`.
    let ends: Vec<char> = vec![prompt.chars().next().unwrap_or('$'), '#'];
    h.wait_for("the first prompt", move |s, _| {
        s.lines().any(|l| {
            l.trim_end()
                .chars()
                .last()
                .is_some_and(|c| ends.contains(&c))
        })
    })
    .await;
    h.type_text("echo one; echo two\n");
    // Typed while a command runs, keys are echoed into its output.
    h.wait_for("the echo to finish", |_, d| {
        d.last_command(None, true)
            .ok()
            .flatten()
            .is_some_and(|b| b.command == "echo one; echo two")
    })
    .await;
    h.type_text("false\n");
    let name = shell.display().to_string();
    h.wait_for("`false` to finish and a new prompt", |_, d| {
        d.last_command(None, true)
            .ok()
            .flatten()
            .is_some_and(|b| b.command == "false")
            && d.blocks(None)
                .ok()
                .and_then(|b| b.last().map(|b| b.state == BlockState::Prompt))
                .unwrap_or(false)
    })
    .await;
    let blocks = h.desktop.blocks(None).expect("a terminal");
    let echo = blocks
        .iter()
        .find(|b| b.command == "echo one; echo two")
        .unwrap_or_else(|| panic!("{name}: the echo block in {blocks:#?}"));
    assert_eq!(
        echo.output,
        ["one", "two"],
        "{name}: {blocks:#?}\n{}",
        h.screen()
    );
    assert_eq!(echo.exit, Some(0), "{name}");
    assert_eq!(echo.state, BlockState::Finished, "{name}");
    let last = blocks
        .iter()
        .rev()
        .find(|b| b.command == "false")
        .expect("false");
    assert_eq!(last.exit, Some(1), "{name}");
    assert!(last.output.is_empty(), "{name}: {last:?}");
    // The failed command is marked on screen, and the newest prompt is
    // a block of its own.
    let screen = h.screen();
    assert!(screen.contains("\u{2717} 1"), "{name}:\n{screen}");
    assert_eq!(
        blocks.last().map(|b| b.state),
        Some(BlockState::Prompt),
        "{name}: {blocks:#?}\n{screen}"
    );
    // Copying the last command's output (`false` printed nothing, so it
    // says so) and jumping to the previous prompt.
    h.desktop
        .run("pane.copy-output".parse().expect("a command"));
    h.key("Escape");
    drop(h.dir);
}

#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn bash_marks_its_commands_after_the_users_bashrc() {
    let Some(bash) = installed("bash") else {
        eprintln!("skipped: bash is not installed");
        return;
    };
    // PS0 (the output's start) needs bash 4.4.
    let version = std::process::Command::new(&bash)
        .args(["-c", "echo $((BASH_VERSINFO[0] * 100 + BASH_VERSINFO[1]))"])
        .output()
        .expect("bash runs");
    let v: u32 = String::from_utf8_lossy(&version.stdout)
        .trim()
        .parse()
        .unwrap_or(0);
    if v < 404 {
        eprintln!("skipped: bash {v} is older than 4.4");
        return;
    }
    // The user's own prompt command reads `$?`: it must still see it.
    marks_commands(
        &bash,
        |home| {
            std::fs::write(
                home.join(".bashrc"),
                "PROMPT_COMMAND='last=$?'\nPS1='[$last]\\$ '\n",
            )
            .expect("write");
        },
        "$",
    )
    .await;
}

#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn zsh_marks_its_commands_after_the_users_zshrc() {
    let Some(zsh) = installed("zsh") else {
        eprintln!("skipped: zsh is not installed");
        return;
    };
    marks_commands(
        &zsh,
        |home| {
            // The user's own .zshenv is loaded too: Debian's and Ubuntu's
            // global zshrc then skips its compinit, which can stop at a
            // question about insecure directories.
            std::fs::write(home.join(".zshenv"), "skip_global_compinit=1\n").expect("write");
            std::fs::write(home.join(".zshrc"), "PROMPT='%# '\n").expect("write");
        },
        "%",
    )
    .await;
}

#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn fish_marks_its_commands() {
    let Some(fish) = installed("fish") else {
        eprintln!("skipped: fish is not installed");
        return;
    };
    marks_commands(
        &fish,
        |home| {
            let conf = home.join(".config/fish");
            std::fs::create_dir_all(&conf).expect("mkdir");
            std::fs::write(
                conf.join("config.fish"),
                "set -g fish_greeting\nfunction fish_prompt; echo -n '> '; end\n",
            )
            .expect("write");
        },
        ">",
    )
    .await;
}

/// PowerShell marks its commands too, with native programs' exit codes.
#[cfg(windows)]
#[tokio::test(flavor = "current_thread")]
async fn powershell_marks_its_commands() {
    let shell = ["pwsh.exe", "powershell.exe"].into_iter().find_map(|name| {
        std::env::split_paths(&std::env::var_os("PATH")?)
            .map(|d| d.join(name))
            .find(|p| p.is_file())
    });
    let Some(shell) = shell else {
        eprintln!("skipped: no PowerShell");
        return;
    };
    let mut h = Harness::new(Some(&shell.display().to_string()), "", |_| {});
    h.wait_for("a prompt", |s, _| s.contains("PS ")).await;
    h.type_text("echo one; echo two\n");
    h.wait_for("the echo to finish", |_, d| {
        d.last_command(None, true)
            .ok()
            .flatten()
            .is_some_and(|b| b.command == "echo one; echo two")
    })
    .await;
    h.type_text("cmd /c exit 3\n");
    h.wait_for("the exit code", |_, d| {
        d.last_command(None, true)
            .ok()
            .flatten()
            .is_some_and(|b| b.command == "cmd /c exit 3" && b.exit == Some(3))
    })
    .await;
    let blocks = h.desktop.blocks(None).expect("a terminal");
    let echo = blocks
        .iter()
        .find(|b| b.command == "echo one; echo two")
        .expect("the echo");
    assert_eq!(echo.output, ["one", "two"], "{blocks:#?}");
    assert_eq!(echo.exit, Some(0));
}

#[tokio::test(flavor = "current_thread")]
async fn needs_you_is_loud_and_done_is_quiet() {
    let mut h = Harness::new(None, "", |_| {});
    h.wait_for("a prompt", |s, _| common::has_prompt(s)).await;
    let first = h.pane();
    // A second workspace; the first pane's agent needs you.
    h.desktop.run("workspace.new".parse().expect("a command"));
    h.wait_for("the second workspace", |s, _| s.contains("1:"))
        .await;
    h.event(
        first,
        EventKind::NeedsYou,
        "wants to use Bash: mysql --password=hunter2hunter2",
    );
    let screen = h.screen();
    let status = screen.lines().last().unwrap_or_default().to_owned();
    assert!(
        status.contains("0:") && status.contains('\u{25cf}'),
        "{status}"
    );
    // The toast; a long workspace name (macOS names it after the test
    // program) cuts its end, which the system notification carries whole.
    assert!(
        screen.contains("claude in 0:") && screen.contains("needs you"),
        "the toast:\n{screen}"
    );
    assert!(
        h.outbox.iter().any(|m| matches!(
            m,
            ServerMsg::Notify { title, body } if title == "claude needs you" && body.contains("wants to use Bash") && !body.contains("hunter2")
        )),
        "a system notification: {:?}",
        h.outbox
    );
    // Asked again: no second toast or notification.
    let sent = h.outbox.len();
    h.event(first, EventKind::NeedsYou, "wants to use Edit");
    h.screen();
    assert!(
        !h.outbox[sent..]
            .iter()
            .any(|m| matches!(m, ServerMsg::Notify { .. }))
    );
    // One key goes there; the badge shows on the pane until it is answered.
    h.desktop
        .run_as(Some(C), "agent.waiting".parse().expect("a command"));
    assert_eq!(h.desktop.session().active_index(), 0);
    let screen = h.screen();
    assert!(
        screen
            .lines()
            .next()
            .unwrap_or_default()
            .contains("needs you"),
        "{screen}"
    );
    h.type_text("y");
    let screen = h.screen();
    assert!(
        !screen
            .lines()
            .next()
            .unwrap_or_default()
            .contains("needs you"),
        "{screen}"
    );
    assert!(h.desktop.waiting().is_empty());

    // A finished turn elsewhere: a tick on its tab, no toast, no
    // system notification; seeing the workspace clears it.
    h.desktop
        .run("workspace.select 1".parse().expect("a command"));
    h.screen();
    let sent = h.outbox.len();
    h.event(first, EventKind::Done, "All tests pass.");
    let screen = h.screen();
    let status = screen.lines().last().unwrap_or_default().to_owned();
    assert!(status.contains('\u{2713}'), "{status}");
    assert!(!screen.contains("finished"), "no toast:\n{screen}");
    assert!(
        !h.outbox[sent..]
            .iter()
            .any(|m| matches!(m, ServerMsg::Notify { .. }))
    );
    h.desktop
        .run("workspace.select 0".parse().expect("a command"));
    let screen = h.screen();
    assert!(!screen.contains('\u{2713}'), "{screen}");
}

#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn a_programs_notification_marks_its_pane() {
    let mut h = Harness::new(None, "[notifications]\nsystem = false\n", |_| {});
    h.wait_for("a prompt", |s, _| common::has_prompt(s)).await;
    h.type_text("printf '\\033]9;Build done\\007'\n");
    h.wait_for("the notification", |s, _| {
        s.contains("needs you: Build done")
    })
    .await;
    assert_eq!(h.desktop.waiting().len(), 1);
    assert!(
        !h.outbox
            .iter()
            .any(|m| matches!(m, ServerMsg::Notify { .. }))
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn marks_printed_by_hand_make_blocks_and_agents_are_saved() {
    let mut h = Harness::new(None, "", |_| {});
    h.wait_for("a prompt", |s, _| common::has_prompt(s)).await;
    // A shell without integration (`sh`): a script prints the marks.
    h.type_text(
        "printf '\\033]133;A\\007$ \\033]133;B\\007make\\n\\033]133;C\\007built\\n\\033]133;D;2\\007\\033]133;A\\007'\n",
    );
    h.wait_for("the block", |_, d| {
        d.last_command(None, true)
            .ok()
            .flatten()
            .is_some_and(|b| b.command == "make" && b.exit == Some(2))
    })
    .await;
    let b = h
        .desktop
        .last_command(None, true)
        .expect("a terminal")
        .expect("a block");
    let all = h.desktop.blocks(None).expect("a terminal");
    assert_eq!(b.output, ["built"], "{all:#?}\n{}", h.screen());
    h.desktop
        .run("pane.copy-output".parse().expect("a command"));
    let screen = h.screen();
    assert!(
        screen.contains("copied 1 line of `make`'s output"),
        "{screen}"
    );

    // An agent its hooks reported: saved for the restore, which types it
    // into the shell again.
    let pane = h.pane();
    h.event(pane, EventKind::Started, "");
    let snap = h.desktop.snapshot();
    let saved = snap
        .panes
        .iter()
        .find(|p| p.id == pane.0)
        .and_then(|p| p.agent.clone())
        .expect("the agent is saved");
    assert_eq!(saved.cli, "claude");
    assert_eq!(saved.account.as_deref(), Some("work"));
    assert_eq!(saved.conversation.as_deref(), Some("conv-1"));
    assert!(!saved.window);
    // Ended: nothing to restore.
    h.event(pane, EventKind::Ended, "");
    let snap2 = h.desktop.snapshot();
    assert!(snap2.panes.iter().all(|p| p.agent.is_none()));

    let config = Config::load(&h.desktop_config()).expect("config");
    let (tx, mut rx) = mpsc::channel(1024);
    let opts = h.opts.clone();
    let (mut d, skipped) = Desktop::from_snapshot(opts, config, tx, &snap).expect("restores");
    assert!(skipped.is_empty(), "{skipped:?}");
    d.handle_client(
        C,
        ClientMsg::Hello {
            version: termos_core::proto::PROTOCOL_VERSION,
            caps: Caps::default(),
            cols: COLS,
            rows: ROWS,
        },
    );
    let mut grid = Grid::new(COLS, ROWS);
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        d.render(C, &mut grid);
        let text = grid.to_text();
        if text.contains("tos agent external --account work --resume --conversation conv-1 claude")
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the agent typed in again:\n{text}"
        );
        if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_millis(200), rx.recv()).await {
            d.on_pty(ev);
        }
    }
}

#[cfg(unix)]
impl Harness {
    fn desktop_config(&self) -> PathBuf {
        self.dir.path().join("config").join("config.toml")
    }
}

/// An app window that wants what the test says.
struct Wanting(Wants);

type Wants = std::sync::Arc<std::sync::Mutex<Option<termos_core::app::AppAttention>>>;

impl termos_core::app::App for Wanting {
    fn title(&self) -> String {
        "Helper".into()
    }

    fn attention(&self) -> Option<termos_core::app::AppAttention> {
        self.0.lock().expect("lock").clone()
    }

    fn handle_key(&mut self, _: KeyEvent) -> termos_core::app::AppEffect {
        termos_core::app::AppEffect::None
    }

    fn render(
        &mut self,
        _: ratatui_core::layout::Rect,
        _: &mut ratatui_core::buffer::Buffer,
        _: &termos_render::theme::Theme,
    ) {
    }
}

struct OpensIt(Wants);

impl termos_core::app::Launcher for OpensIt {
    fn open(
        &self,
        _: termos_core::app::LaunchKind,
        _: &str,
        _: &termos_core::app::LaunchContext<'_>,
    ) -> Result<Box<dyn termos_core::app::App>, String> {
        Ok(Box::new(Wanting(Wants::clone(&self.0))))
    }
}

/// TermOS's own agent and the harness are app windows: they mark their
/// tab, and prefix `j` finds them, like the agents in terminals (D-132).
#[tokio::test]
async fn an_app_window_that_waits_is_found() {
    use termos_core::app::AppAttention::{Done, Failed, NeedsYou};
    let wants = Wants::default();
    let mut h = Harness::with_launcher(
        None,
        "",
        |_| {},
        Some(std::sync::Arc::new(OpensIt(Wants::clone(&wants)))),
    );
    let shell = h.pane();
    let run = |h: &mut Harness, command: &str| {
        h.desktop.run(command.parse().expect("a command"));
    };
    run(&mut h, "agent.open");
    let app = h.desktop.focused().expect("the window");
    assert_ne!(app, shell);
    let says = |h: &mut Harness, what| {
        *wants.lock().expect("lock") = what;
        h.desktop.on_pty(PtyEvent::Wake(app));
        let _ = h.screen();
        h.outbox
            .drain(..)
            .filter(|m| matches!(m, ServerMsg::Notify { .. }))
            .count()
    };
    // In the window the user is in: marked, not announced.
    assert_eq!(says(&mut h, Some(NeedsYou("asks to run: make".into()))), 0);
    assert_eq!(h.desktop.waiting().len(), 1);
    // Answered there: a key takes the mark away, and it stays away.
    h.type_text("y");
    assert!(h.desktop.waiting().is_empty());
    assert_eq!(says(&mut h, Some(NeedsYou("asks to run: make".into()))), 0);
    assert!(h.desktop.waiting().is_empty(), "the same question again");
    // A key can bring the next question, with no work in the background
    // to say so.
    *wants.lock().expect("lock") = Some(NeedsYou("asks to run: rm".into()));
    h.type_text("y");
    assert_eq!(h.desktop.waiting().len(), 1);

    // Elsewhere: announced once, and found.
    assert_eq!(says(&mut h, None), 0);
    run(&mut h, "workspace.new");
    assert_eq!(says(&mut h, Some(NeedsYou("asks to run: test".into()))), 1);
    assert_eq!(says(&mut h, Some(NeedsYou("asks to run: test".into()))), 0);
    let waiting = h.desktop.waiting();
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].0, app);
    assert_eq!(waiting[0].1.who, "Helper");
    run(&mut h, "agent.waiting");
    assert_eq!(h.desktop.focused(), Some(app));

    // It went on by itself (approved from the command center).
    run(&mut h, "workspace.new");
    assert_eq!(says(&mut h, None), 0);
    assert!(h.desktop.waiting().is_empty());
    // A turn that failed is as loud as a question.
    assert_eq!(says(&mut h, Some(Failed("no credit left".into()))), 1);
    assert_eq!(h.desktop.waiting().len(), 1);
    assert_eq!(says(&mut h, None), 0);
    // Finished: a quiet mark.
    assert_eq!(says(&mut h, Some(Done("All done here.".into()))), 0);
    assert_eq!(h.desktop.waiting().len(), 1);

    // In front, but the user's terminal is not (another program is, or the
    // console is locked): nobody is looking (D-135).
    run(&mut h, "agent.waiting");
    assert_eq!(h.desktop.focused(), Some(app));
    assert_eq!(says(&mut h, None), 0);
    h.desktop.handle_client(C, ClientMsg::Focus(false));
    assert_eq!(says(&mut h, Some(NeedsYou("asks to run: ls".into()))), 1);
    assert_eq!(says(&mut h, None), 0);
    assert_eq!(says(&mut h, Some(Done("Done meanwhile.".into()))), 0);
    assert_eq!(h.desktop.waiting().len(), 1);
}

/// A command that failed on another machine is not taken for one here, and an
/// agent in a layout's pane without a prompt is found (D-135).
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn asking_about_a_remote_command_and_an_agent_without_a_prompt() {
    let mut h = Harness::new(None, "", |_| {});
    let layouts = h.dir.path().join("config/layouts");
    std::fs::create_dir_all(&layouts).expect("mkdir");
    let got_file = h.dir.path().join("got");
    // The shell stays in front of what it starts.
    let agent = format!(
        "stty raw -echo; printf '\\033[?2004hrea''dy'; cat > {}; echo ended",
        got_file.display()
    );
    std::fs::write(
        layouts.join("two.toml"),
        format!("[[pane]]\nfocus = true\n[[pane]]\nsplit = \"right\"\nexec = true\ncommand = {agent:?}\n"),
    )
    .expect("write");
    h.wait_for("a prompt", |s, _| common::has_prompt(s)).await;
    h.desktop.run("layout.open two".parse().expect("a command"));
    h.wait_for("the stand-in", |s, _| s.contains("ready")).await;
    let here = h.desktop.focused().expect("a pane");
    let there = {
        let panes = h.desktop.session().active().panes();
        *panes.iter().find(|p| **p != here).expect("two panes")
    };
    h.event(there, EventKind::Started, "");
    let got = || std::fs::read_to_string(&got_file).unwrap_or_default();
    // A command that failed here stays one from here, wherever the pane is
    // when it is asked about.
    h.type_text(
        "printf '\\033]133;A\\007$ \\033]133;B\\007make here\\n\\033]133;C\\007error: y\\n\\033]133;D;3\\007\\033]133;A\\007'\n",
    );
    h.wait_for("the first block", |_, d| {
        let last = d.last_command(None, true).ok().flatten();
        last.is_some_and(|b| b.exit == Some(3))
    })
    .await;
    h.type_text(
        "sh -c \"printf '\\033]7;file://web1.invalid/srv/app\\007far-'; echo away; read x; echo came-''back\"\n",
    );
    h.wait_for("the other machine", |s, _| s.contains("far-away"))
        .await;
    h.desktop.run("pane.ask-agent".parse().expect("a command"));
    h.wait_for("the first paste", |_, _| got().ends_with("\x1b[201~"))
        .await;
    let text = got();
    assert!(
        text.contains("make here") && !text.contains("not this machine"),
        "{text:?}"
    );
    h.desktop.run("pane.focus-left".parse().expect("a command"));
    assert_eq!(h.desktop.focused(), Some(here));
    // Not with Ctrl-C, which throws away what is typed before the shell is
    // back.
    h.type_text("\n");
    h.wait_for("this machine", |s, _| s.contains("came-back"))
        .await;
    // Not ssh: what a shell on the other side of one prints.
    h.type_text(
        "sh -c \"printf '\\033]7;file://web1.invalid/srv/app\\007\\033]133;A\\007$ \\033]133;B\\007make deploy\\n\\033]133;C\\007error: x\\n\\033]133;D;2\\007\\033]133;A\\007'; cat\"\n",
    );
    h.wait_for("the block", |_, d| {
        let last = d.last_command(None, true).ok().flatten();
        last.is_some_and(|b| b.exit == Some(2))
    })
    .await;
    h.desktop.run("pane.ask-agent".parse().expect("a command"));
    h.wait_for("the paste", |_, _| {
        got().contains("make deploy") && got().ends_with("\x1b[201~")
    })
    .await;
    let text = got();
    assert!(
        text.contains("in /srv/app on web1.invalid (not this machine):"),
        "{text:?}"
    );
    assert_eq!(h.desktop.focused(), Some(there));
}

/// `pane.ask-agent` (D-134): a failed command goes into the prompt of the
/// agent that works there, masked and not sent; with none, TermOS offers
/// to start one.
#[cfg(unix)]
#[tokio::test]
async fn a_failed_command_goes_to_the_agent_that_works_there() {
    let mut h = Harness::new(None, "", |_| {});
    let dir = h.dir.path().join("proj");
    std::fs::create_dir_all(dir.join(".git")).expect("mkdir");
    let proj = dir.display().to_string();
    let run = |h: &mut Harness, command: &str| {
        h.desktop.run(command.parse().expect("a command"));
    };
    // An agent's prompt: takes pasted text as it is, keeps what it gets.
    async fn stand_in(h: &mut Harness, dir: &str, file: &str) -> PaneId {
        let pane = h.desktop.focused().expect("a pane");
        h.type_text(&format!(
            "cd {dir} && stty raw -echo && printf '\\033[?2004hrea''dy' && exec cat > {file}\n"
        ));
        h.wait_for("the stand-in", |s, _| {
            // The echo of the command does not have the word in one piece.
            // The active tab has the name of what runs.
            s.contains("ready") && s.contains(":cat*")
        })
        .await;
        h.event(pane, EventKind::Started, "");
        pane
    }
    h.wait_for("a prompt", |s, _| common::has_prompt(s)).await;
    let command = h.pane();
    h.type_text(&format!(
        "cd {proj}; printf '\\033]133;A\\007$ \\033]133;B\\007make test\\n\\033]133;C\\007token=q8w7e6r5t4\\nerror: x\\n\\033]133;D;2\\007\\033]133;A\\007'\n"
    ));
    h.wait_for("the block", |_, d| {
        d.last_command(None, true)
            .ok()
            .flatten()
            .is_some_and(|b| b.exit == Some(2))
    })
    .await;

    // Nobody there: a menu of agents to start.
    h.key("C-b");
    h.key("e");
    let screen = h.screen();
    assert!(
        screen.contains("No agent here: `make test`") && screen.contains("Ask TermOS's agent"),
        "{screen}"
    );
    h.key("Escape");

    // One in another workspace, which works in the project.
    run(&mut h, "workspace.new");
    h.wait_for("a prompt", |s, _| common::has_prompt(s)).await;
    // Its hooks said it runs, but the shell has the terminal (it was
    // suspended, or killed): the text would go to the shell.
    let shell = h.desktop.focused().expect("a pane");
    h.type_text(&format!("cd {proj}\n"));
    h.event(shell, EventKind::Started, "");
    h.desktop.focus_pane(Some(command)).expect("focus");
    h.key("C-b");
    h.key("e");
    let screen = h.screen();
    assert!(screen.contains("No agent here"), "{screen}");
    h.key("Escape");
    // It ended without a word, and something else runs there now.
    let start = |h: &mut Harness, name: &str| {
        h.type_text(&format!("cat > {name}\n"));
        dir.join(name)
    };
    h.desktop.focus_pane(Some(shell)).expect("focus");
    let agent = start(&mut h, "agent");
    h.wait_for("the agent", |s, _| agent.exists() && s.contains(":cat*"))
        .await;
    h.event(shell, EventKind::Started, "");
    h.key("C-d");
    let editor = start(&mut h, "editor");
    h.wait_for("the editor", |_, _| editor.exists()).await;
    h.desktop.focus_pane(Some(command)).expect("focus");
    h.key("C-b");
    h.key("e");
    let screen = h.screen();
    assert!(screen.contains("No agent here"), "{screen}");
    h.key("Escape");
    h.desktop.focus_pane(Some(shell)).expect("focus");
    h.key("C-d");
    let far = stand_in(&mut h, &proj, "far").await;
    h.desktop.focus_pane(Some(command)).expect("focus");
    run(&mut h, "pane.ask-agent");
    assert_eq!(h.desktop.focused(), Some(far), "it is shown");
    let received = |file: &str| {
        let file = dir.join(file);
        move || std::fs::read_to_string(&file).unwrap_or_default()
    };
    let got = received("far");
    h.wait_for("the paste", |_, _| got().ends_with("\x1b[201~"))
        .await;
    let text = got();
    assert!(
        text.starts_with("\x1b[200~This command failed (exit status 2) in "),
        "{text:?}"
    );
    assert!(
        text.contains("make test") && text.contains("token=[redacted]\rerror: x\r```"),
        "{text:?}"
    );
    assert!(!text.contains("q8w7"), "{text:?}");

    // One beside the command comes first.
    h.desktop.focus_pane(Some(command)).expect("focus");
    run(&mut h, "pane.split-right");
    h.wait_for("a prompt", |s, _| common::has_prompt(s)).await;
    let near = stand_in(&mut h, &proj, "near").await;
    assert_ne!(near, far);
    h.desktop.focus_pane(Some(command)).expect("focus");
    h.key("C-b");
    h.key("e");
    assert_eq!(h.desktop.focused(), Some(near));
    let got = received("near");
    h.wait_for("the paste", |_, _| got().ends_with("\x1b[201~"))
        .await;
    // Waiting for an answer: nothing is pasted into its question.
    let before = got().len();
    h.desktop.focus_pane(Some(command)).expect("focus");
    h.event(near, EventKind::NeedsYou, "wants to use Bash");
    run(&mut h, "pane.ask-agent");
    let screen = h.screen();
    assert!(screen.contains("waits for an answer"), "{screen}");
    // Looking through its choices is not an answer yet.
    h.key("Down");
    h.wait_for("the key", |_, _| got().len() > before).await;
    let before = got().len();
    h.desktop.focus_pane(Some(command)).expect("focus");
    run(&mut h, "pane.ask-agent");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(got().len(), before);
    h.key("Enter");
    h.wait_for("the answer", |_, _| got().len() > before).await;
    h.desktop.focus_pane(Some(command)).expect("focus");
    run(&mut h, "pane.ask-agent");
    h.wait_for("the paste", |_, _| got().ends_with("\x1b[201~"))
        .await;
}

/// A review window of `dir` that sends what it is told to, and an agent's
/// own window there.
#[cfg(unix)]
struct Reviews {
    dir: PathBuf,
    said: Said,
    /// What was typed into the agent's window; `true`: sent.
    typed: std::sync::Arc<std::sync::Mutex<Vec<(String, bool)>>>,
    busy: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

#[cfg(unix)]
type Said = std::sync::Arc<std::sync::Mutex<Vec<termos_core::app::AgentSaid>>>;

#[cfg(unix)]
struct ReviewWindow(PathBuf, Said);

#[cfg(unix)]
impl termos_core::app::App for ReviewWindow {
    fn title(&self) -> String {
        "Review: proj".into()
    }
    fn reviews(&self) -> Option<PathBuf> {
        Some(self.0.clone())
    }
    fn reopen(&self) -> Option<String> {
        Some(format!("review.open {}", self.0.display()))
    }
    fn agents_said(&mut self, said: Vec<termos_core::app::AgentSaid>) {
        *self.1.lock().expect("lock") = said;
    }
    fn handle_key(&mut self, k: KeyEvent) -> termos_core::app::AppEffect {
        use termos_core::app::AppEffect;
        match k.code {
            termos_core::input::KeyCode::Char('s') => AppEffect::TellAgent {
                worktree: None,
                dir: self.0.clone(),
                text: "please fix\nthis".into(),
                paste: false,
            },
            termos_core::input::KeyCode::Char('e') => {
                AppEffect::Command(format!("file.edit {}", self.0.join("a.rs").display()))
            }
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

#[cfg(unix)]
struct OwnAgent {
    dir: PathBuf,
    typed: std::sync::Arc<std::sync::Mutex<Vec<(String, bool)>>>,
    busy: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

#[cfg(unix)]
impl termos_core::app::App for OwnAgent {
    fn title(&self) -> String {
        "Agent".into()
    }
    fn works_in(&self) -> Option<PathBuf> {
        Some(self.dir.clone())
    }
    fn busy(&self) -> bool {
        self.busy.load(std::sync::atomic::Ordering::Relaxed)
    }
    fn handle_paste(&mut self, text: &str) -> termos_core::app::AppEffect {
        self.typed.lock().expect("lock").push((text.into(), false));
        termos_core::app::AppEffect::Redraw
    }
    fn handle_key(&mut self, k: KeyEvent) -> termos_core::app::AppEffect {
        if k.code == termos_core::input::KeyCode::Enter
            && let Some(t) = self.typed.lock().expect("lock").last_mut()
        {
            t.1 = true;
        }
        termos_core::app::AppEffect::Redraw
    }
    fn render(
        &mut self,
        _: ratatui_core::layout::Rect,
        _: &mut ratatui_core::buffer::Buffer,
        _: &termos_render::theme::Theme,
    ) {
    }
}

#[cfg(unix)]
impl termos_core::app::Launcher for Reviews {
    fn open(
        &self,
        kind: termos_core::app::LaunchKind,
        _: &str,
        _: &termos_core::app::LaunchContext<'_>,
    ) -> Result<Box<dyn termos_core::app::App>, String> {
        Ok(match kind {
            termos_core::app::LaunchKind::Agent => Box::new(OwnAgent {
                dir: self.dir.clone(),
                typed: std::sync::Arc::clone(&self.typed),
                busy: std::sync::Arc::clone(&self.busy),
            }),
            _ => Box::new(ReviewWindow(self.dir.clone(), Said::clone(&self.said))),
        })
    }
}

/// A review's comments (D-139) go to the agent that works in the folder,
/// also one typed into a shell or TermOS's own, and stay in the window
/// until then.
#[cfg(unix)]
#[tokio::test]
async fn a_reviews_comments_go_to_the_agent_that_did_the_work() {
    let place = tempfile::tempdir().expect("tempdir");
    let dir = place.path().join("proj");
    std::fs::create_dir_all(dir.join(".git")).expect("mkdir");
    let proj = dir.display().to_string();
    let (said, typed) = (Said::default(), std::sync::Arc::default());
    let busy = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut h = Harness::with_launcher(
        None,
        "[dev]\neditor = \"env\"\n",
        |_| {},
        Some(std::sync::Arc::new(Reviews {
            dir: dir.clone(),
            said: Said::clone(&said),
            typed: std::sync::Arc::clone(&typed),
            busy: std::sync::Arc::clone(&busy),
        })),
    );
    let run = |h: &mut Harness, command: &str| {
        h.desktop.run(command.parse().expect("a command"));
    };
    let review = |h: &mut Harness| {
        run(h, "review.open");
        h.desktop.focused().expect("the window")
    };
    let open = |h: &Harness| h.desktop.session().active().panes().len();
    let received = |file: &str| {
        let file = dir.join(file);
        move || std::fs::read_to_string(&file).unwrap_or_default()
    };
    h.wait_for("a prompt", |s, _| common::has_prompt(s)).await;
    let shell = h.pane();

    // Nobody works there: a choice, and the window keeps the comments.
    let window = review(&mut h);
    h.type_text("s");
    let screen = h.screen();
    assert!(
        screen.contains("No agent works here") && screen.contains("Copy the comments"),
        "{screen}"
    );
    h.key("Escape");
    assert!(h.desktop.session().find(window).is_some());
    // Asked for again, the same window shows.
    h.desktop.focus_pane(Some(shell)).expect("focus");
    assert_eq!(review(&mut h), window);
    // The clipboard, with the window still there.
    h.type_text("s");
    run(&mut h, &format!("review.send {} copy", window.0));
    h.screen();
    assert!(
        h.outbox
            .iter()
            .any(|m| matches!(m, ServerMsg::Clipboard(t) if t == "please fix\nthis"))
    );
    h.key("Escape");

    // An agent typed into the shell.
    async fn stand_in(h: &mut Harness, dir: &str, file: &str) {
        let pane = h.desktop.focused().expect("a pane");
        h.type_text(&format!(
            "cd {dir} && stty raw -echo && printf '\\033[?2004hrea''dy' && exec cat > {file}\n"
        ));
        h.wait_for("the stand-in", |s, _| {
            s.contains("ready") && s.contains(":cat*")
        })
        .await;
        h.event(pane, EventKind::Started, "");
    }
    h.desktop.focus_pane(Some(shell)).expect("focus");
    run(&mut h, &format!("review.send {} {}", window.0, shell.0));
    h.desktop.focus_pane(Some(window)).expect("focus");
    h.key("q");
    run(&mut h, "pane.kill");
    stand_in(&mut h, &proj, "first").await;
    // It asks something: the comments wait, in their window.
    let window = review(&mut h);
    h.event(shell, EventKind::NeedsYou, "wants to use Bash");
    h.type_text("s");
    let screen = h.screen();
    assert!(screen.contains("answer claude first"), "{screen}");
    // Its question can be seen: the keys go there now.
    assert_eq!(h.desktop.focused(), Some(shell));
    assert!(screen.contains("ready"), "{screen}");
    assert!(h.desktop.session().find(window).is_some());
    // An answer begun is not finished with an Enter meant for the comments:
    // the user looks and presses it.
    h.type_text("the te");
    let got = received("first");
    h.wait_for("the keys", |_, _| got() == "the te").await;
    assert_eq!(review(&mut h), window, "the same window, with its comments");
    h.type_text("s");
    let mut all = "the te\x1b[200~please fix\rthis\x1b[201~".to_owned();
    h.wait_for("the comments", |_, _| got() == all).await;
    let screen = h.screen();
    assert!(
        screen.contains("look at claude, then press Enter"),
        "{screen}"
    );
    assert_eq!(h.desktop.focused(), Some(shell));
    // In the middle of a turn it may ask something its hooks do not tell of,
    // and a message begun is the user's to finish.
    h.key("Enter");
    all.push('\r');
    for (kind, typed) in [
        (EventKind::Working, ""),
        (EventKind::Done, "now delete the "),
    ] {
        h.event(shell, kind, "");
        h.type_text(typed);
        review(&mut h);
        h.type_text("s");
        all.push_str(typed);
        all.push_str("\x1b[200~please fix\rthis\x1b[201~");
        h.wait_for("the comments", |_, _| got() == all).await;
        assert!(h.screen().contains("then press Enter"));
        h.key("Enter");
        all.push('\r');
        h.wait_for("the Enter", |_, _| got() == all).await;
    }
    // It is done and nobody typed: sent.
    let window = review(&mut h);
    h.type_text("s");
    all.push_str("\x1b[200~please fix\rthis\x1b[201~\r");
    h.wait_for("the comments", |_, _| got() == all).await;
    assert_eq!(h.desktop.focused(), Some(shell));
    assert!(
        h.desktop.session().find(window).is_none(),
        "the review is done"
    );

    // What it says at the end of its turn, for as long as that is its last
    // word.
    let finished = |h: &mut Harness, pane: PaneId, text: &str| {
        h.desktop
            .agent_event(AgentEvent {
                pane: pane.0,
                cli: "claude".into(),
                kind: EventKind::Done,
                message: "short".into(),
                conversation: None,
                account: None,
                cwd: None,
                said: Some(text.into()),
                pid: None,
                of_subagent: false,
                reminder: false,
            })
            .expect("a pane");
    };
    let heard = || {
        let all = said.lock().expect("lock").clone();
        all.into_iter()
            .map(|s| (s.who, s.text.to_string()))
            .collect::<Vec<_>>()
    };
    finished(&mut h, shell, "I changed a.rs.\nAnd more.");
    review(&mut h);
    let words = |t: &str| vec![("claude".to_owned(), t.to_owned())];
    assert_eq!(heard(), words("I changed a.rs.\nAnd more."));
    h.event(shell, EventKind::Working, "");
    assert_eq!(heard(), []);
    finished(&mut h, shell, "Now b.rs.");
    assert_eq!(heard(), words("Now b.rs."));

    // A second agent there: the one that finished last comes first.
    run(&mut h, "workspace.new");
    h.wait_for("a prompt", |s, _| common::has_prompt(s)).await;
    let second = h.desktop.focused().expect("a pane");
    stand_in(&mut h, &proj, "second").await;
    let window = review(&mut h);
    finished(&mut h, second, "All of it.");
    // Both had a part in it, the last one first.
    assert_eq!(heard(), [words("All of it."), words("Now b.rs.")].concat());
    h.event(shell, EventKind::Working, "");
    assert_eq!(heard(), [], "one of them is at it");
    finished(&mut h, shell, "Now b.rs.");
    finished(&mut h, second, "All of it.");
    h.type_text("s");
    let screen = h.screen();
    assert!(
        screen.contains("Which agent gets the comments?"),
        "{screen}"
    );
    assert!(screen.contains("(finished last)"), "{screen}");
    h.key("Enter");
    let got = received("second");
    h.wait_for("the comments", |_, _| got().ends_with("this\x1b[201~\r"))
        .await;
    assert!(h.desktop.session().find(window).is_none());
    // An old menu's choice does nothing.
    run(&mut h, &format!("review.send {} {}", window.0, second.0));
    let screen = h.screen();
    assert!(screen.contains("that review is closed"), "{screen}");

    // The editor opens over the window, not behind it.
    let window = review(&mut h);
    let before = open(&h);
    h.type_text("e");
    assert_eq!(open(&h), before + 1);
    let editor = h.desktop.focused().expect("the editor");
    assert_ne!(editor, window);
    let ws = h.desktop.session().active();
    assert!(ws.is_floating(editor));
    assert_eq!(ws.float_rect(editor), ws.float_rect(window));
    run(&mut h, "pane.kill");
}

/// An agent that is gone says nothing: what it began is over with it. One
/// that it started in its own pane is not another one there.
#[cfg(unix)]
#[tokio::test]
async fn it_is_known_which_agents_still_run() {
    let mut h = Harness::new(None, "", |_| {});
    let dir = h.dir.path().to_owned();
    h.wait_for("a prompt", |s, _| common::has_prompt(s)).await;
    let pane = h.pane();
    let say = |h: &mut Harness, cli: &str, kind| {
        h.desktop
            .agent_event(AgentEvent {
                pane: pane.0,
                cli: cli.into(),
                kind,
                message: String::new(),
                conversation: Some(cli.into()),
                account: None,
                cwd: None,
                said: None,
                pid: None,
                of_subagent: false,
                reminder: false,
            })
            .expect("a pane");
    };
    let start = |h: &mut Harness, name: &str| {
        let file = dir.join(name);
        h.type_text(&format!("cat > {}\n", file.display()));
        file
    };
    assert_eq!(h.desktop.agents_running(), []);
    let file = start(&mut h, "one");
    h.wait_for("an agent", |s, _| file.exists() && s.contains(":cat*"))
        .await;
    assert_eq!(h.desktop.agents_running(), [], "nobody has said a word");
    say(&mut h, "claude", EventKind::Started);
    let first = h.desktop.agents_running();
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].0, pane);
    std::thread::sleep(Duration::from_millis(5));
    for kind in [EventKind::Started, EventKind::Working, EventKind::Ended] {
        say(&mut h, "codex", kind);
        assert_eq!(h.desktop.agents_running(), first);
    }
    say(&mut h, "claude", EventKind::Working);
    assert_eq!(h.desktop.agents_running(), first);
    // It ends without a word, and then there is another one.
    h.key("C-d");
    h.wait_for("the shell", |s, _| !s.contains(":cat*")).await;
    assert_eq!(h.desktop.agents_running(), []);
    let file = start(&mut h, "two");
    h.wait_for("the next", |s, _| file.exists() && s.contains(":cat*"))
        .await;
    say(&mut h, "claude", EventKind::Working);
    let second = h.desktop.agents_running();
    assert_eq!(second.len(), 1);
    assert!(second[0].1 > first[0].1, "{second:?} {first:?}");
}

/// The review of a folder is there again after a restart.
#[cfg(unix)]
#[tokio::test]
async fn a_review_comes_back_with_the_session() {
    let place = tempfile::tempdir().expect("tempdir");
    let launcher = std::sync::Arc::new(Reviews {
        dir: place.path().to_owned(),
        said: Said::default(),
        typed: std::sync::Arc::default(),
        busy: std::sync::Arc::default(),
    });
    let mut h = Harness::with_launcher(None, "", |_| {}, Some(launcher));
    h.desktop.run(
        format!("review.open {}", place.path().display())
            .parse()
            .expect("a command"),
    );
    assert!(h.screen().contains("Review: proj"));
    let snap = h.desktop.snapshot();
    let config = Config::load(&h.desktop_config()).expect("config");
    let (tx, _rx) = mpsc::channel(1024);
    let (again, skipped) =
        Desktop::from_snapshot(h.opts.clone(), config, tx, &snap).expect("restores");
    assert!(skipped.is_empty(), "{skipped:?}");
    assert_eq!(again.session().active().floats.len(), 1);
}

/// An agent whose hooks say nothing may be asking something: the comments
/// go into its prompt, and the Enter is the user's. One that takes no pastes
/// gets nothing: each line would be a message.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_review_presses_enter_only_where_hooks_speak() {
    for (paste, says) in [
        ("", "does not take pasted text now"),
        ("\\033[?2004h", "look at codex, then press Enter"),
    ] {
        let place = tempfile::tempdir().expect("tempdir");
        let dir = place.path().join("proj");
        std::fs::create_dir_all(dir.join(".git")).expect("mkdir");
        // Found by its program's name alone.
        let codex = place.path().join("codex");
        std::fs::copy("/bin/sh", &codex).expect("a stand-in");
        let mut h = Harness::with_launcher(
            None,
            "",
            |_| {},
            Some(std::sync::Arc::new(Reviews {
                dir: dir.clone(),
                said: Said::default(),
                typed: std::sync::Arc::default(),
                busy: std::sync::Arc::default(),
            })),
        );
        h.wait_for("a prompt", |s, _| common::has_prompt(s)).await;
        let shell = h.pane();
        // The shell said its folder at its prompt, which is not the agent's.
        h.type_text(&format!(
            "printf '\\033]7;file://%s\\033\\\\' '{}'; cd '{}' && stty raw -echo && printf '{paste}rea''dy' && '{}' -c 'cat > heard; :'\n",
            place.path().display(),
            dir.display(),
            codex.display()
        ));
        h.wait_for("the stand-in", |s, _| {
            s.contains("ready") && s.contains(":codex*")
        })
        .await;
        h.desktop.run("review.open".parse().expect("a command"));
        let window = h.desktop.focused().expect("the window");
        assert_ne!(window, shell);
        h.type_text("s");
        let screen = h.screen();
        assert!(screen.contains(says), "{screen}");
        assert!(
            h.outbox
                .iter()
                .any(|m| matches!(m, ServerMsg::Clipboard(t) if t == "please fix\nthis"))
        );
        let got = || std::fs::read_to_string(dir.join("heard")).unwrap_or_default();
        if paste.is_empty() {
            // Still in the review.
            assert_eq!(h.desktop.focused(), Some(window));
            assert_eq!(got(), "");
        } else {
            h.wait_for("the comments", |_, _| {
                got() == "\x1b[200~please fix\rthis\x1b[201~"
            })
            .await;
            assert_eq!(h.desktop.focused(), Some(shell));
        }
    }
}

/// TermOS's own agent gets them too: sent when it is ready, else left in
/// its prompt.
#[cfg(unix)]
#[tokio::test]
async fn a_reviews_comments_reach_termos_own_agent() {
    use std::sync::atomic::Ordering::Relaxed;
    let place = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(place.path().join(".git")).expect("mkdir");
    let typed = std::sync::Arc::<std::sync::Mutex<Vec<(String, bool)>>>::default();
    let busy = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut h = Harness::with_launcher(
        None,
        "",
        |_| {},
        Some(std::sync::Arc::new(Reviews {
            dir: place.path().to_owned(),
            said: Said::default(),
            typed: std::sync::Arc::clone(&typed),
            busy: std::sync::Arc::clone(&busy),
        })),
    );
    let run = |h: &mut Harness, command: &str| {
        h.desktop.run(command.parse().expect("a command"));
    };
    run(&mut h, "agent.open");
    let agent = h.desktop.focused().expect("the agent");
    for (works, says) in [
        (false, "sent the review to Agent"),
        (true, "in Agent's prompt"),
    ] {
        busy.store(works, Relaxed);
        run(&mut h, "review.open");
        h.type_text("s");
        assert_eq!(h.desktop.focused(), Some(agent));
        let screen = h.screen();
        assert!(screen.contains(says), "{screen}");
        let last = typed.lock().expect("lock").last().cloned();
        assert_eq!(last, Some(("please fix\nthis".to_owned(), !works)));
    }
}
