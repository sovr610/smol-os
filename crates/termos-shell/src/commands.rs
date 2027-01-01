// SPDX-License-Identifier: GPL-3.0-or-later
//! Named desktop commands, shared by key bindings, the command palette and
//! (from M3) the JSON-RPC control API.
//!
//! Every command has a canonical text form, `name [argument]`, e.g.
//! `pane.split-right`, `pane.resize-left 5`, `workspace.select 2`,
//! `layout.select tiled`.

use std::fmt;
use std::str::FromStr;

use termos_core::ids::PaneId;
use termos_render::theme::ThemeBase;
use termos_wm::layout::{Direction, Preset};
use termos_wm::workspace::{Snap, SplitHow};

/// Something the desktop can do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Split(SplitHow),
    NewFloat,
    KillPane,
    Focus(Direction),
    FocusNext,
    FocusPrev,
    FocusLast,
    SwapNext,
    SwapPrev,
    Resize(Direction, u16),
    Zoom,
    ToggleFloat,
    Minimize,
    RestoreMinimized,
    SnapFloat(Snap),
    /// Name the focused pane (a prompt).
    PaneRename,
    /// Maximize the focused floating window, or give it its size back (a
    /// tiled pane zooms).
    MaximizeToggle,
    LayoutNext,
    LayoutSelect(Preset),
    WorkspaceNew,
    WorkspaceNext,
    WorkspacePrev,
    WorkspaceLast,
    WorkspaceSelect(usize),
    WorkspaceRename,
    WorkspaceKill,
    CopyMode,
    CopyModePageUp,
    Paste,
    Palette,
    /// The TermOS menu (D-085).
    Menu,
    Keys,
    Notifications,
    Tutorial,
    /// About TermOS (D-089).
    AboutOpen,
    ReloadConfig,
    SendPrefix,
    Quit,
    /// Detach this client; the session keeps running.
    Detach,
    SessionNew,
    SessionNext,
    SessionPrev,
    SessionSwitch(String),
    SessionRename,
    /// Restore saved sessions that are not running.
    SessionRestore,
    /// Switch this client's theme (all clients' from the control API).
    ThemeSelect(ThemeBase),
    /// Open an image in the viewer (a path, which may contain spaces).
    ImageOpen(String),
    /// Open a markdown document in the viewer.
    MarkdownOpen(String),
    /// Open the file manager in a folder (empty: the focused pane's).
    FilesOpen(String),
    /// Open a file with what suits it: folders in the file manager,
    /// pictures and markdown in their viewers, the rest in the editor.
    FileOpen(String),
    /// Edit a file with `$VISUAL` or `$EDITOR` in a new pane.
    FileEdit(String),
    /// Open a file with the system's own program for it (D-122).
    FileOpenSystem(String),
    MonitorOpen,
    NetworkOpen,
    /// A window running `termos update install` (D-077).
    UpdateOpen,
    SettingsOpen,
    /// The gallery of themes, layouts and widgets (D-126).
    GalleryOpen,
    /// A window exporting the settings to an archive in the home folder.
    SettingsExport,
    /// A window importing a settings archive (it asks which).
    SettingsImport,
    /// Run a project task (build, run, test, or one from termos.toml) in
    /// a panel.
    Task(String),
    /// The Git UI (lazygit, D-053).
    GitOpen,
    /// The clipboard history (D-050).
    ClipboardOpen,
    /// Forget the clipboard history (pinned entries stay).
    ClipboardClear,
    /// A new agent window (a profile name, or empty: the default).
    AgentOpen(String),
    /// The same with a provider and perhaps a model: "openai fixture-model".
    AgentWith(String),
    /// The ways to an AI agent, for who has none yet (D-153).
    StartOpen,
    /// Resume a saved agent conversation (empty: pick one).
    AgentResume(String),
    /// An external CLI agent (Claude Code, Codex…) in a terminal window.
    AgentExternal(String),
    /// Install Claude Code or Codex CLI (`termos agent install`, D-094).
    AgentInstall(String),
    /// Sign in to an MCP server of TermOS's own agent (`termos mcp login`,
    /// D-161).
    McpLogin(String),
    /// Update the CLI agents TermOS installed.
    AgentUpdate,
    /// Make an account the one a CLI uses: "claude work" (D-097).
    AccountUse(String),
    /// An account task in a window of its own (`termos account …`):
    /// "add claude", "sign-in claude work", "budget claude work",
    /// "statusline claude on" (D-097).
    AccountTask(String),
    /// The usage app (D-097).
    UsageOpen,
    /// The coding harness, planning a goal if given (D-100).
    HarnessOpen(String),
    /// Best-of-N in the harness: "claude:2,codex:1 the prompt" (D-114).
    HarnessBest(String),
    /// All plans of the harness (D-179).
    PlansOpen,
    /// The window of one of them, by its id.
    PlansShow(String),
    /// Continue the focused agent window's conversation as another
    /// account (D-097).
    AgentSwap(String),
    /// The agents' audit logs (empty: the newest).
    AuditOpen(String),
    /// The command center (D-093).
    CenterOpen,
    /// Go to the agent waiting longest for the user (D-115).
    AgentWaiting,
    /// Copy mode at the previous prompt (OSC 133, D-116).
    PromptPrev,
    /// Copy mode at the next prompt.
    PromptNext,
    /// Copy the last command's output in the focused pane.
    CopyOutput,
    /// The focused pane's last command and its output, into an agent's
    /// prompt: the one working there, or a new one (`claude`, `termos`).
    AskAgent(Option<String>),
    /// Hint mode over the focused pane: labels on links, paths, hashes or
    /// addresses (`url`, `path`, `hash`, `ip`, `any`; D-118).
    Hints(String),
    /// Search every terminal pane's text; `true`: in every session.
    SearchAll(bool),
    /// Say when the focused pane's next command finishes, however long it
    /// takes (D-118).
    NotifyWhenDone,
    /// Open a layout: `NAME [DIR]` (D-120).
    LayoutOpen(String),
    /// Save the active workspace as a layout.
    LayoutSave(String),
    /// Show or hide the drop-down terminal.
    QuickToggle,
    /// Type into every terminal pane of the workspace at once, or stop.
    WorkspaceSync,
    /// Add the focused pane to the panes typed into at once, or take it
    /// out.
    PaneSync,
    /// Type a saved command (by name).
    SnippetRun(String),
    /// A pane running `ssh HOST`.
    SshOpen(String),
    /// Start or stop recording the focused pane.
    PaneRecord,
    /// The monitor's process view; with a pid, only that process and its
    /// descendants (D-122).
    ProcessesOpen(String),
    /// The package manager app (D-110).
    PackagesOpen,
    /// Devices that may use this TermOS from a browser (D-184).
    WebOpen,
    /// `termos pkg ARGS` in a window: "install devroot gcc" (D-110).
    PkgRun(String),
    /// A window making the dev rootfs (`termos devroot create`).
    DevrootCreate,
    /// A shell in the dev rootfs, in the focused pane's folder.
    DevrootEnter,
    /// A new git worktree for the task in the argument, opened as a
    /// workspace (D-114).
    WorktreeNew(String),
    /// A worktree as a workspace: its agent, a shell, its servers (empty:
    /// the focused pane's).
    WorktreeOpen(String),
    /// The same for one just made: its agent starts with its title as the
    /// first message (D-134).
    WorktreeStart(String),
    /// The review window of a worktree (empty: the focused pane's).
    WorktreeReview(String),
    /// `termos worktree ARGS` in a window: "merge fix-login".
    WorktreeRun(String),
    /// The same for the worktree in a folder: "merge /path" (two
    /// repositories can have worktrees of one name).
    WorktreeAt(String),
    /// What the agents did each day (D-139).
    AgentDays,
    /// The review window of the checkout a folder is in (empty: the focused
    /// pane's), against its last commit (D-139).
    ReviewOpen(String),
    /// The same against a branch: `BRANCH [FOLDER]`.
    ReviewSince(String),
    /// The same against where the last agent's turn began (D-141).
    ReviewTurn(String),
    /// `termos commit` for this checkout, in a window.
    ReviewCommit(String),
    /// `termos check` for this checkout, in a window (D-141).
    ReviewCheck(String),
    /// `termos pr follow` for this checkout, in a window that is put aside
    /// (D-157).
    ReviewFollow(String),
    /// The agents' turns in the checkout a folder is in (empty: the focused
    /// pane's), to take one back (D-141).
    UndoOpen(String),
    /// The comments of the review in this window to an agent: its pane, a
    /// CLI to start, or `copy` (the menu's choice).
    ReviewSend(PaneId, String),
    /// Lock the screen (a TermOS image's console, D-124).
    SessionLock,
    /// Lock, then suspend the machine (an image).
    SystemSuspend,
    /// Save the sessions and restart the machine (an image; asks first).
    SystemRestart,
    /// Save the sessions and turn the machine off (an image; asks first).
    SystemPowerOff,
    /// The screen's backlight up or down, in percent (an image).
    DisplayBrightness(i8),
    /// The displays' modes, scale, order and mirroring (an image, D-128).
    DisplaysOpen,
    /// The default output's volume up or down, in percent (an image).
    SoundVolume(i8),
    /// Mute or unmute the default output (an image).
    SoundMute,
    /// Read the volume again for the status line (the Sound page asks
    /// after changing it).
    SoundRefresh,
    /// The outputs and their volumes (an image).
    SoundOpen,
    /// The Network window on its Bluetooth page (an image).
    BluetoothOpen,
    /// The image's time zone (`Europe/Paris`).
    ClockZone(String),
}

/// Static description of a command name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandInfo {
    pub name: &'static str,
    pub description: &'static str,
    /// Example argument shown in the palette, if the command takes one.
    pub arg: Option<&'static str>,
}

const fn info(name: &'static str, description: &'static str) -> CommandInfo {
    CommandInfo {
        name,
        description,
        arg: None,
    }
}

/// Every command name, in palette order.
pub const COMMANDS: &[CommandInfo] = &[
    info("pane.split-right", "Split: new pane to the right"),
    info("pane.split-down", "Split: new pane below"),
    info("pane.split-auto", "Split along the longer side (BSP)"),
    info("pane.new-float", "New floating shell window"),
    info("pane.kill", "Close the focused pane"),
    info("pane.focus-left", "Focus the pane to the left"),
    info("pane.focus-right", "Focus the pane to the right"),
    info("pane.focus-up", "Focus the pane above"),
    info("pane.focus-down", "Focus the pane below"),
    info("pane.next", "Focus the next pane"),
    info("pane.prev", "Focus the previous pane"),
    info("pane.last", "Focus the previously focused pane"),
    info("pane.swap-next", "Swap with the next pane"),
    info("pane.swap-prev", "Swap with the previous pane"),
    CommandInfo {
        name: "pane.resize-left",
        description: "Move the border left",
        arg: Some("1"),
    },
    CommandInfo {
        name: "pane.resize-right",
        description: "Move the border right",
        arg: Some("1"),
    },
    CommandInfo {
        name: "pane.resize-up",
        description: "Move the border up",
        arg: Some("1"),
    },
    CommandInfo {
        name: "pane.resize-down",
        description: "Move the border down",
        arg: Some("1"),
    },
    info("pane.zoom", "Zoom (maximize) the pane, or unzoom"),
    info("pane.float", "Float the pane, or tile it again"),
    info("pane.minimize", "Minimize the floating window"),
    info("pane.restore", "Restore the last minimized window"),
    info(
        "pane.snap-left",
        "Snap the floating window to the left half",
    ),
    info(
        "pane.snap-right",
        "Snap the floating window to the right half",
    ),
    info("pane.snap-top", "Snap the floating window to the top half"),
    info(
        "pane.snap-bottom",
        "Snap the floating window to the bottom half",
    ),
    info("pane.snap-max", "Maximize the floating window"),
    info("pane.snap-center", "Center the floating window"),
    info("layout.next", "Next layout preset"),
    CommandInfo {
        name: "layout.select",
        description: "Layout preset",
        arg: Some("tiled"),
    },
    info("workspace.new", "New workspace"),
    info("workspace.next", "Next workspace"),
    info("workspace.prev", "Previous workspace"),
    info("workspace.last", "Previously used workspace"),
    CommandInfo {
        name: "workspace.select",
        description: "Go to workspace",
        arg: Some("0"),
    },
    info("pane.rename", "Name this pane"),
    info(
        "pane.maximize",
        "Maximize the floating window, or restore it",
    ),
    info("workspace.rename", "Rename the workspace"),
    info("workspace.kill", "Close the workspace and its panes"),
    info("copy-mode", "Scroll back, select and copy (vi keys)"),
    info("copy-mode.page-up", "Copy mode, one page up"),
    info("paste", "Paste the copy buffer"),
    info("palette", "Command palette"),
    info("menu", "The TermOS menu"),
    info("keys", "Show all key bindings"),
    info("notifications", "Notification center"),
    info("tutorial", "Open the tutorial"),
    info("about.open", "About TermOS: version, files, licence"),
    info("config.reload", "Reload config.toml"),
    info("send-prefix", "Send the prefix key to the pane"),
    info("session.quit", "Close this session and all its panes"),
    info("client.detach", "Detach (the session keeps running)"),
    info("session.new", "New session"),
    info("session.next", "Next session"),
    info("session.prev", "Previous session"),
    CommandInfo {
        name: "session.switch",
        description: "Switch to session",
        arg: Some("main"),
    },
    info("session.rename", "Rename this session"),
    info("session.restore", "Restore saved sessions"),
    CommandInfo {
        name: "theme.select",
        description: "Theme",
        arg: Some("auto"),
    },
    CommandInfo {
        name: "image.open",
        description: "Open an image",
        arg: Some("photo.png"),
    },
    CommandInfo {
        name: "markdown.open",
        description: "Open a markdown document",
        arg: Some("README.md"),
    },
    info("files.open", "Files: browse this folder"),
    info("monitor.open", "System monitor"),
    info("task.build", "Build this project"),
    info("task.run", "Run this project"),
    info("task.test", "Test this project"),
    CommandInfo {
        name: "task",
        description: "Run a project task",
        arg: Some("lint"),
    },
    info("git.open", "Git (lazygit)"),
    info(
        "packages.open",
        "Packages: mise, the dev rootfs, the system, Podman",
    ),
    info(
        "web.open",
        "Remote access: TermOS in a browser or on a phone, links to look",
    ),
    CommandInfo {
        name: "pkg.run",
        description: "Install, remove or upgrade packages in a window",
        arg: Some("install devroot gcc"),
    },
    info(
        "devroot.enter",
        "Dev rootfs: a shell in Debian (apt, no root)",
    ),
    info(
        "devroot.create",
        "Dev rootfs: download and set up Debian 13",
    ),
    info("network.open", "Network: connections and Wi-Fi"),
    info("update.open", "Updates: install a newer TermOS"),
    info(
        "gallery.open",
        "Gallery: themes, layouts and widgets to install",
    ),
    info(
        "settings.export",
        "Export the settings to an archive (for another machine)",
    ),
    info(
        "settings.import",
        "Import settings from an exported archive",
    ),
    info("settings.open", "Settings"),
    info("clipboard.open", "Clipboard history"),
    info("clipboard.clear", "Forget the clipboard history"),
    info(
        "start.open",
        "AI: get started (an agent CLI, an API key or a model on this computer)",
    ),
    info("agent.open", "AI agent: a new conversation"),
    CommandInfo {
        name: "agent.open",
        description: "AI agent with a profile",
        arg: Some("default"),
    },
    info("agent.resume", "AI agent: resume a conversation"),
    info(
        "agent.days",
        "AI agents: what they did each day, by title and folder",
    ),
    CommandInfo {
        name: "agent.external",
        description: "External agent (Claude Code, Codex…)",
        arg: Some("claude"),
    },
    info(
        "agent.codex-local",
        "Codex CLI on a model on this computer, without an account",
    ),
    CommandInfo {
        name: "agent.install",
        description: "Install Claude Code, Codex, Gemini or Antigravity CLI (checked)",
        arg: Some("claude"),
    },
    info(
        "agent.update",
        "Update the coding CLIs that TermOS installed",
    ),
    CommandInfo {
        name: "mcp.login",
        description: "Sign in to an MCP server for TermOS's agent, in the browser",
        arg: Some("linear"),
    },
    CommandInfo {
        name: "account.use",
        description: "Use another Claude Code or Codex account",
        arg: Some("claude work"),
    },
    info(
        "usage.open",
        "Usage and accounts: every Claude Code and Codex account",
    ),
    info(
        "harness.open",
        "Harness: plan a goal over Claude Code, Codex and API models",
    ),
    info("plans.open", "Plans: at work, waiting, cut off and done"),
    info(
        "worktree.new",
        "Worktree: a new branch and folder for a task, as a workspace",
    ),
    CommandInfo {
        name: "worktree.new",
        description: "Worktree for this task",
        arg: Some("fix the login form"),
    },
    info(
        "worktree.open",
        "Worktree: open as a workspace (agent, shell, servers)",
    ),
    CommandInfo {
        name: "worktree.open",
        description: "Worktree: open this one as a workspace",
        arg: Some("fix-login"),
    },
    info(
        "worktree.review",
        "Worktree: review its changes, answer its agent, merge",
    ),
    info(
        "review.open",
        "Review: what changed here since the last commit",
    ),
    info(
        "review.turn",
        "Review: what the last agent's turn here changed",
    ),
    info(
        "review.commit",
        "Commit here: shows what changed and asks first",
    ),
    info(
        "review.check",
        "Check here: runs the project's checks, lint and tests",
    ),
    info(
        "review.follow",
        "Follow the pull request here: its checks and comments",
    ),
    info(
        "undo.open",
        "Undo: the agents' turns here, to take one back",
    ),
    CommandInfo {
        name: "review.since",
        description: "Review: what changed here since this branch",
        arg: Some("main"),
    },
    CommandInfo {
        name: "worktree.run",
        description: "Worktree: `termos worktree` in a window",
        arg: Some("list --all"),
    },
    CommandInfo {
        name: "harness.open",
        description: "Harness: plan this goal",
        arg: Some("add a --verbose flag"),
    },
    CommandInfo {
        name: "harness.best",
        description: "Best of N: one prompt to several backends, compared",
        arg: Some("claude:2,codex:1 add retries"),
    },
    CommandInfo {
        name: "account.add",
        description: "Add a Claude Code, Codex or Gemini CLI account",
        arg: Some("claude"),
    },
    CommandInfo {
        name: "account.sign-in",
        description: "Sign in to an account (the CLI's own sign-in)",
        arg: Some("claude work"),
    },
    CommandInfo {
        name: "account.key",
        description: "Use an API key for a Claude Code, Codex or Gemini CLI account",
        arg: Some("claude work"),
    },
    CommandInfo {
        name: "account.budget",
        description: "Token budgets for an account (shown in the usage app)",
        arg: Some("claude work"),
    },
    CommandInfo {
        name: "account.statusline",
        description: "Claude Code's plan limits in the usage app (on or off)",
        arg: Some("claude on"),
    },
    CommandInfo {
        name: "agent.swap",
        description: "Continue this agent window as another account",
        arg: Some("work"),
    },
    info("audit.open", "AI agent audit logs"),
    info(
        "center.open",
        "The command center: AI and system, live and over time",
    ),
    info("agent.waiting", "Go to the agent waiting longest for you"),
    info("pane.prompt-prev", "Scroll back to the previous prompt"),
    info("pane.prompt-next", "Scroll on to the next prompt"),
    info("pane.copy-output", "Copy the last command's output"),
    info(
        "pane.ask-agent",
        "Ask an agent about the last command (its output pasted, not sent)",
    ),
    info("pane.hints", "Hints: label links and paths to open or copy"),
    CommandInfo {
        name: "pane.hints",
        description: "Hints: label links and paths to open or copy",
        arg: Some("path"),
    },
    info("search.all", "Search the text of every pane"),
    CommandInfo {
        name: "search.all",
        description: "Search the text of every pane",
        arg: Some("--all-sessions"),
    },
    info(
        "pane.notify-when-done",
        "Tell me when this pane's command finishes",
    ),
    CommandInfo {
        name: "layout.open",
        description: "Open a layout: its workspaces, panes and commands",
        arg: Some("dev"),
    },
    CommandInfo {
        name: "layout.save",
        description: "Save this workspace as a layout",
        arg: Some("dev"),
    },
    info("quick.toggle", "Drop-down terminal: show or hide"),
    info(
        "workspace.sync",
        "Type into every pane of this workspace at once",
    ),
    info("pane.sync", "Type into this pane with the others, or stop"),
    CommandInfo {
        name: "snippet.run",
        description: "Type a saved command",
        arg: Some("deploy"),
    },
    CommandInfo {
        name: "ssh.open",
        description: "SSH to a host in a new pane",
        arg: Some("example.org"),
    },
    info("pane.record", "Record this pane, or stop recording"),
    info("processes.open", "Processes: see, end, pause and renice"),
    info("session.lock", "Lock the screen (TermOS images)"),
    info(
        "system.suspend",
        "Lock and suspend the computer (TermOS images)",
    ),
    info("system.restart", "Restart the computer (TermOS images)"),
    info("system.power-off", "Shut the computer down (TermOS images)"),
    CommandInfo {
        name: "clock.zone",
        description: "Set the time zone (TermOS images)",
        arg: Some("Europe/Paris"),
    },
    CommandInfo {
        name: "display.brightness",
        description: "Change the screen's brightness, in percent (TermOS images)",
        arg: Some("+10"),
    },
    info(
        "displays.open",
        "Displays: modes, scale, order, mirror or extend (TermOS images)",
    ),
    CommandInfo {
        name: "sound.volume",
        description: "Change the volume, in percent (TermOS images)",
        arg: Some("+5"),
    },
    info("sound.mute", "Mute or unmute the sound (TermOS images)"),
    info("sound.refresh", "Show the volume again in the status line"),
    info(
        "sound.open",
        "Sound: outputs and their volumes (TermOS images)",
    ),
    info(
        "bluetooth.open",
        "Bluetooth: pair and connect devices (TermOS images)",
    ),
    CommandInfo {
        name: "file.open",
        description: "Open a file",
        arg: Some("notes.txt"),
    },
    CommandInfo {
        name: "file.edit",
        description: "Edit a file",
        arg: Some("notes.txt"),
    },
    CommandInfo {
        name: "file.open-system",
        description: "Open a file with the system's program for it",
        arg: Some("report.pdf"),
    },
];

/// Commands whose argument is the rest of the line: a path, spaces and
/// all. The flag says whether the path may be left out.
const PATH_COMMANDS: [(&str, bool); 12] = [
    ("image.open", false),
    ("markdown.open", false),
    ("files.open", true),
    ("review.open", true),
    ("review.commit", true),
    ("review.turn", true),
    ("review.check", true),
    ("review.follow", true),
    ("undo.open", true),
    // Before `file.open`, which it starts with.
    ("file.open-system", false),
    ("file.open", false),
    ("file.edit", false),
];

fn path_command(name: &str, path: String) -> Option<Command> {
    Some(match name {
        "image.open" => Command::ImageOpen(path),
        "markdown.open" => Command::MarkdownOpen(path),
        "files.open" => Command::FilesOpen(path),
        "review.open" => Command::ReviewOpen(path),
        "review.commit" => Command::ReviewCommit(path),
        "review.turn" => Command::ReviewTurn(path),
        "review.check" => Command::ReviewCheck(path),
        "review.follow" => Command::ReviewFollow(path),
        "undo.open" => Command::UndoOpen(path),
        "file.open" => Command::FileOpen(path),
        "file.edit" => Command::FileEdit(path),
        "file.open-system" => Command::FileOpenSystem(path),
        _ => return None,
    })
}

/// Error for an unknown or malformed command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandError(pub String);

impl fmt::Display for CommandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CommandError {}

fn snap_name(s: Snap) -> &'static str {
    match s {
        Snap::LeftHalf => "left",
        Snap::RightHalf => "right",
        Snap::TopHalf => "top",
        Snap::BottomHalf => "bottom",
        Snap::Maximize => "max",
        Snap::Center => "center",
    }
}

fn dir_name(d: Direction) -> &'static str {
    match d {
        Direction::Left => "left",
        Direction::Right => "right",
        Direction::Up => "up",
        Direction::Down => "down",
    }
}

impl FromStr for Command {
    type Err = CommandError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        // Account commands take the CLI and more words (D-097).
        for (name, words, example) in [
            ("account.use", 2, "claude work"),
            ("account.add", 1, "claude"),
            ("account.sign-in", 2, "claude work"),
            ("account.key", 2, "claude work"),
            ("account.budget", 2, "claude work"),
            ("account.statusline", 2, "claude on"),
        ] {
            if let Some(rest) = s.trim_start().strip_prefix(name)
                && (rest.is_empty() || rest.starts_with(char::is_whitespace))
            {
                let given: Vec<&str> = rest.split_whitespace().collect();
                if given.len() != words {
                    return Err(CommandError(format!("`{name}` needs {example}")));
                }
                let arg = given.join(" ");
                return Ok(match name {
                    "account.use" => Command::AccountUse(arg),
                    _ => Command::AccountTask(format!(
                        "{} {arg}",
                        name.trim_start_matches("account.")
                    )),
                });
            }
        }
        // `termos pkg`'s arguments are the rest of the line (D-110).
        if let Some(rest) = s.trim_start().strip_prefix("pkg.run")
            && (rest.is_empty() || rest.starts_with(char::is_whitespace))
        {
            let args = rest.split_whitespace().collect::<Vec<_>>().join(" ");
            if args.is_empty() {
                return Err(CommandError(
                    "`pkg.run` needs `termos pkg`'s arguments".into(),
                ));
            }
            return Ok(Command::PkgRun(args));
        }
        // A worktree's title, or `termos worktree`'s arguments (D-114).
        for name in ["worktree.new", "worktree.run"] {
            if let Some(rest) = s.trim_start().strip_prefix(name)
                && (rest.is_empty() || rest.starts_with(char::is_whitespace))
            {
                let rest = rest.split_whitespace().collect::<Vec<_>>().join(" ");
                return match name {
                    "worktree.new" => Ok(Command::WorktreeNew(rest)),
                    _ if rest.is_empty() => Err(CommandError(
                        "`worktree.run` needs `termos worktree`'s arguments".into(),
                    )),
                    _ => Ok(Command::WorktreeRun(rest)),
                };
            }
        }
        // Best-of-N: the backends, then the prompt (D-114).
        if let Some(rest) = s.trim_start().strip_prefix("harness.best")
            && (rest.is_empty() || rest.starts_with(char::is_whitespace))
        {
            let rest = rest.trim();
            if rest.split_whitespace().count() < 2 {
                return Err(CommandError(
                    "`harness.best` needs the backends and a prompt: claude:2,codex:1 add retries"
                        .into(),
                ));
            }
            return Ok(Command::HarnessBest(rest.to_owned()));
        }
        // A layout's name and folder, and a snippet's name, are the rest
        // of the line (D-120).
        for name in ["layout.open", "snippet.run"] {
            if let Some(rest) = s.trim_start().strip_prefix(name)
                && (rest.is_empty() || rest.starts_with(char::is_whitespace))
            {
                let rest = rest.trim().to_owned();
                if rest.is_empty() {
                    return Err(CommandError(format!("`{name}` needs a name")));
                }
                return Ok(if name == "layout.open" {
                    Command::LayoutOpen(rest)
                } else {
                    Command::SnippetRun(rest)
                });
            }
        }
        // What to do, then a folder with its spaces (D-139).
        if let Some(rest) = s.trim_start().strip_prefix("worktree.at ") {
            let (verb, dir) = rest.trim().split_once(' ').unwrap_or((rest.trim(), ""));
            let known = ["commit", "merge", "pr", "archive", "discard", "open"];
            if !known.contains(&verb) || dir.trim().is_empty() {
                return Err(CommandError(
                    "`worktree.at` needs commit, merge, pr, archive, discard or open, and a folder"
                        .into(),
                ));
            }
            return Ok(Command::WorktreeAt(format!("{verb} {}", dir.trim())));
        }
        // A branch, then a folder with its spaces (D-139).
        if let Some(rest) = s.trim_start().strip_prefix("review.since")
            && (rest.is_empty() || rest.starts_with(char::is_whitespace))
        {
            let rest = rest.trim();
            if rest.is_empty() {
                return Err(CommandError("`review.since` needs a branch: main".into()));
            }
            return Ok(Command::ReviewSince(rest.to_owned()));
        }
        if let Some(rest) = s.trim_start().strip_prefix("review.send ") {
            return match rest.trim().split_once(' ') {
                Some((window, to)) => match window.parse::<u64>() {
                    Ok(w) => Ok(Command::ReviewSend(PaneId(w), to.trim().to_owned())),
                    Err(_) => Err(CommandError(format!("`{window}` is not a window"))),
                },
                None => Err(CommandError(
                    "`review.send` needs a window and an agent".into(),
                )),
            };
        }
        // A goal is the rest of the line too (D-100).
        if let Some(rest) = s.trim_start().strip_prefix("harness.open")
            && (rest.is_empty() || rest.starts_with(char::is_whitespace))
        {
            return Ok(Command::HarnessOpen(rest.trim().to_owned()));
        }
        // A provider, and a model.
        if let Some(rest) = s.trim_start().strip_prefix("agent.with")
            && (rest.is_empty() || rest.starts_with(char::is_whitespace))
        {
            if rest.trim().is_empty() {
                return Err(CommandError(
                    "`agent.with` needs a provider's name, and may have a model's".into(),
                ));
            }
            return Ok(Command::AgentWith(rest.trim().to_owned()));
        }
        // Nobody can sign in to a server with a space in its name. The window
        // says so, and why.
        if let Some(rest) = s.trim_start().strip_prefix("mcp.login")
            && (rest.is_empty() || rest.starts_with(char::is_whitespace))
        {
            if rest.trim().is_empty() {
                return Err(CommandError(
                    "`mcp.login` needs the server's name in [agents.mcp]".into(),
                ));
            }
            return Ok(Command::McpLogin(rest.trim().to_owned()));
        }
        // Named after a file, a model on this computer can have spaces (D-160).
        if let Some(command) = crate::desktop::codex_local::on_a_model(s) {
            return Ok(command);
        }
        // A path is the rest of the line, spaces and all.
        for (name, optional) in PATH_COMMANDS {
            if let Some(rest) = s.trim_start().strip_prefix(name)
                && (rest.is_empty() || rest.starts_with(char::is_whitespace))
            {
                let path = rest.trim();
                if path.is_empty() && !optional {
                    return Err(CommandError(format!("`{name}` needs a file")));
                }
                return path_command(name, path.to_owned())
                    .ok_or_else(|| CommandError(format!("`{name}`: unknown command")));
            }
        }
        let mut parts = s.split_whitespace();
        let name = parts.next().unwrap_or("");
        let arg = parts.next();
        if parts.next().is_some() {
            return Err(CommandError(format!("`{s}`: too many arguments")));
        }
        let no_arg = |c: Command| -> Result<Command, CommandError> {
            match arg {
                None => Ok(c),
                Some(_) => Err(CommandError(format!("`{name}` takes no argument"))),
            }
        };
        let cells = || -> Result<u16, CommandError> {
            arg.map_or(Ok(1), |a| {
                a.parse::<u16>()
                    .ok()
                    .filter(|n| *n > 0)
                    .ok_or_else(|| CommandError(format!("`{name}`: `{a}` is not a cell count")))
            })
        };
        let dir = |d: &str| match d {
            "left" => Some(Direction::Left),
            "right" => Some(Direction::Right),
            "up" => Some(Direction::Up),
            "down" => Some(Direction::Down),
            _ => None,
        };
        if let Some(d) = name.strip_prefix("pane.focus-").and_then(dir) {
            return no_arg(Command::Focus(d));
        }
        if let Some(d) = name.strip_prefix("pane.resize-").and_then(dir) {
            return Ok(Command::Resize(d, cells()?));
        }
        if let Some(snap) = name.strip_prefix("pane.snap-") {
            let snap = match snap {
                "left" => Snap::LeftHalf,
                "right" => Snap::RightHalf,
                "top" => Snap::TopHalf,
                "bottom" => Snap::BottomHalf,
                "max" => Snap::Maximize,
                "center" => Snap::Center,
                _ => return Err(CommandError(format!("unknown command `{name}`"))),
            };
            return no_arg(Command::SnapFloat(snap));
        }
        match name {
            "pane.split-right" => no_arg(Command::Split(SplitHow::Right)),
            "pane.split-down" => no_arg(Command::Split(SplitHow::Down)),
            "pane.split-auto" => no_arg(Command::Split(SplitHow::Auto)),
            "pane.new-float" => no_arg(Command::NewFloat),
            "pane.kill" => no_arg(Command::KillPane),
            "pane.next" => no_arg(Command::FocusNext),
            "pane.prev" => no_arg(Command::FocusPrev),
            "pane.last" => no_arg(Command::FocusLast),
            "pane.swap-next" => no_arg(Command::SwapNext),
            "pane.swap-prev" => no_arg(Command::SwapPrev),
            "pane.zoom" => no_arg(Command::Zoom),
            "pane.float" => no_arg(Command::ToggleFloat),
            "pane.minimize" => no_arg(Command::Minimize),
            "pane.restore" => no_arg(Command::RestoreMinimized),
            "layout.next" => no_arg(Command::LayoutNext),
            "layout.select" => {
                let a = arg.ok_or_else(|| {
                    CommandError(
                        "`layout.select` needs a preset: even-horizontal, even-vertical, main-vertical, main-horizontal or tiled".into(),
                    )
                })?;
                Preset::from_name(a)
                    .map(Command::LayoutSelect)
                    .ok_or_else(|| CommandError(format!("unknown layout preset `{a}`")))
            }
            "workspace.new" => no_arg(Command::WorkspaceNew),
            "workspace.next" => no_arg(Command::WorkspaceNext),
            "workspace.prev" => no_arg(Command::WorkspacePrev),
            "workspace.last" => no_arg(Command::WorkspaceLast),
            "workspace.select" => {
                let a = arg.ok_or_else(|| {
                    CommandError("`workspace.select` needs a workspace number".into())
                })?;
                a.parse::<usize>()
                    .map(Command::WorkspaceSelect)
                    .map_err(|_| CommandError(format!("`{a}` is not a workspace number")))
            }
            "workspace.rename" => no_arg(Command::WorkspaceRename),
            "workspace.kill" => no_arg(Command::WorkspaceKill),
            "copy-mode" => no_arg(Command::CopyMode),
            "copy-mode.page-up" => no_arg(Command::CopyModePageUp),
            "paste" => no_arg(Command::Paste),
            "palette" => no_arg(Command::Palette),
            "menu" => no_arg(Command::Menu),
            "pane.rename" => no_arg(Command::PaneRename),
            "pane.maximize" => no_arg(Command::MaximizeToggle),
            "keys" => no_arg(Command::Keys),
            "notifications" => no_arg(Command::Notifications),
            "tutorial" => no_arg(Command::Tutorial),
            "about.open" => no_arg(Command::AboutOpen),
            "monitor.open" => no_arg(Command::MonitorOpen),
            "task.build" => no_arg(Command::Task("build".into())),
            "task.run" => no_arg(Command::Task("run".into())),
            "task.test" => no_arg(Command::Task("test".into())),
            "task" => match arg {
                Some(t) => Ok(Command::Task(t.to_owned())),
                None => Err(CommandError("`task` needs a task name".into())),
            },
            "git.open" => no_arg(Command::GitOpen),
            "packages.open" => no_arg(Command::PackagesOpen),
            "web.open" => no_arg(Command::WebOpen),
            "devroot.create" => no_arg(Command::DevrootCreate),
            "devroot.enter" => no_arg(Command::DevrootEnter),
            "worktree.open" => Ok(Command::WorktreeOpen(arg.unwrap_or("").to_owned())),
            "worktree.start" => match arg {
                Some(name) => Ok(Command::WorktreeStart(name.to_owned())),
                None => Err(CommandError("worktree.start needs a worktree's name".into())),
            },
            "worktree.review" => Ok(Command::WorktreeReview(arg.unwrap_or("").to_owned())),
            "agent.open" => Ok(Command::AgentOpen(arg.unwrap_or("").to_owned())),
            "start.open" => no_arg(Command::StartOpen),
            "agent.resume" => Ok(Command::AgentResume(arg.unwrap_or("").to_owned())),
            "agent.external" => match arg {
                Some(a) => Ok(Command::AgentExternal(a.to_owned())),
                None => Err(CommandError(
                    "`agent.external` needs a name: claude, codex, gemini, antigravity, aider, opencode or one from [agents.external]".into(),
                )),
            },
            "agent.codex-local" => no_arg(crate::desktop::codex_local::any()),
            "agent.install" => match arg {
                Some(a) => Ok(Command::AgentInstall(a.to_owned())),
                None => Err(CommandError(
                    "`agent.install` needs a name: claude, codex, gemini or antigravity".into(),
                )),
            },
            "agent.update" => no_arg(Command::AgentUpdate),
            "agent.days" => no_arg(Command::AgentDays),
            "plans.open" => no_arg(Command::PlansOpen),
            "plans.show" => match arg {
                Some(id) => Ok(Command::PlansShow(id.to_owned())),
                None => Err(CommandError("`plans.show` needs a plan's id".into())),
            },
            "usage.open" => no_arg(Command::UsageOpen),
            "agent.swap" => match arg {
                Some(a) => Ok(Command::AgentSwap(a.trim().to_owned())),
                None => Err(CommandError("`agent.swap` needs an account name".into())),
            },
            "audit.open" => Ok(Command::AuditOpen(arg.unwrap_or("").to_owned())),
            "center.open" => no_arg(Command::CenterOpen),
            "agent.waiting" => no_arg(Command::AgentWaiting),
            "pane.prompt-prev" => no_arg(Command::PromptPrev),
            "pane.prompt-next" => no_arg(Command::PromptNext),
            "pane.copy-output" => no_arg(Command::CopyOutput),
            "pane.ask-agent" => Ok(Command::AskAgent(arg.map(str::to_owned))),
            "pane.hints" => match arg {
                None => Ok(Command::Hints(String::new())),
                Some(a) if termos_term::links::FILTERS.contains(&a) => {
                    Ok(Command::Hints(if a == "any" { String::new() } else { a.to_owned() }))
                }
                Some(a) => Err(CommandError(format!(
                    "`pane.hints`: `{a}` is not url, path, hash, ip or any"
                ))),
            },
            "search.all" => match arg {
                None => Ok(Command::SearchAll(false)),
                Some("--all-sessions") => Ok(Command::SearchAll(true)),
                Some(a) => Err(CommandError(format!(
                    "`search.all`: `{a}` is not --all-sessions"
                ))),
            },
            "pane.notify-when-done" => no_arg(Command::NotifyWhenDone),
            "layout.save" => match arg {
                Some(a) if termos_core::layouts::valid_name(a) => Ok(Command::LayoutSave(a.to_owned())),
                Some(a) => Err(CommandError(format!(
                    "`layout.save`: `{a}` is not a name (letters, digits, - _ .)"
                ))),
                None => Err(CommandError("`layout.save` needs a name".into())),
            },
            "quick.toggle" => no_arg(Command::QuickToggle),
            "workspace.sync" => no_arg(Command::WorkspaceSync),
            "pane.sync" => no_arg(Command::PaneSync),
            "ssh.open" => match arg {
                Some(a) if termos_core::ssh_config::valid_host(a) => Ok(Command::SshOpen(a.to_owned())),
                Some(a) => Err(CommandError(format!("`ssh.open`: `{a}` is not a host"))),
                None => Err(CommandError("`ssh.open` needs a host".into())),
            },
            "pane.record" => no_arg(Command::PaneRecord),
            "session.lock" => no_arg(Command::SessionLock),
            "clock.zone" => match arg {
                Some(z) if termos_core::timezones::valid_zone(z) => Ok(Command::ClockZone(z.to_owned())),
                Some(z) => Err(CommandError(format!("`clock.zone`: `{z}` is not a time zone"))),
                None => Err(CommandError("`clock.zone` needs a zone, like Europe/Paris".into())),
            },
            "system.suspend" => no_arg(Command::SystemSuspend),
            "system.restart" => no_arg(Command::SystemRestart),
            "system.power-off" => no_arg(Command::SystemPowerOff),
            "display.brightness" => match arg.map(|a| a.trim_start_matches('+').parse::<i8>()) {
                Some(Ok(d)) if (-100..=100).contains(&d) && d != 0 => {
                    Ok(Command::DisplayBrightness(d))
                }
                _ => Err(CommandError(
                    "`display.brightness` takes a change in percent: +10 or -10".into(),
                )),
            },
            "displays.open" => no_arg(Command::DisplaysOpen),
            "sound.volume" => match arg.map(|a| a.trim_start_matches('+').parse::<i8>()) {
                Some(Ok(d)) if (-100..=100).contains(&d) && d != 0 => Ok(Command::SoundVolume(d)),
                _ => Err(CommandError(
                    "`sound.volume` takes a change in percent: +5 or -5".into(),
                )),
            },
            "sound.mute" => no_arg(Command::SoundMute),
            "sound.refresh" => no_arg(Command::SoundRefresh),
            "sound.open" => no_arg(Command::SoundOpen),
            "bluetooth.open" => no_arg(Command::BluetoothOpen),
            "processes.open" => match arg {
                None => Ok(Command::ProcessesOpen(String::new())),
                Some(a) if a.parse::<u32>().is_ok() => Ok(Command::ProcessesOpen(a.to_owned())),
                Some(a) => Err(CommandError(format!(
                    "`processes.open`: `{a}` is not a process id"
                ))),
            },
            "network.open" => no_arg(Command::NetworkOpen),
            "update.open" => no_arg(Command::UpdateOpen),
            "gallery.open" => no_arg(Command::GalleryOpen),
            "settings.export" => no_arg(Command::SettingsExport),
            "settings.import" => no_arg(Command::SettingsImport),
            "settings.open" => no_arg(Command::SettingsOpen),
            "clipboard.open" => no_arg(Command::ClipboardOpen),
            "clipboard.clear" => no_arg(Command::ClipboardClear),
            "config.reload" => no_arg(Command::ReloadConfig),
            "send-prefix" => no_arg(Command::SendPrefix),
            "session.quit" => no_arg(Command::Quit),
            "client.detach" => no_arg(Command::Detach),
            "session.new" => no_arg(Command::SessionNew),
            "session.next" => no_arg(Command::SessionNext),
            "session.prev" => no_arg(Command::SessionPrev),
            "session.rename" => no_arg(Command::SessionRename),
            "session.restore" => no_arg(Command::SessionRestore),
            "session.switch" => arg
                .map(|a| Command::SessionSwitch(a.to_owned()))
                .ok_or_else(|| CommandError("`session.switch` needs a session name".into())),
            "theme.select" => {
                let a = arg.ok_or_else(|| {
                    CommandError(
                        "`theme.select` needs a theme: auto, dark, light or high-contrast".into(),
                    )
                })?;
                a.parse::<ThemeBase>()
                    .map(Command::ThemeSelect)
                    .map_err(CommandError)
            }
            "" => Err(CommandError("empty command".into())),
            _ => Err(CommandError(format!("unknown command `{name}`"))),
        }
    }
}

impl fmt::Display for Command {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Command::Split(SplitHow::Right) => f.write_str("pane.split-right"),
            Command::Split(SplitHow::Down) => f.write_str("pane.split-down"),
            Command::Split(SplitHow::Auto) => f.write_str("pane.split-auto"),
            Command::NewFloat => f.write_str("pane.new-float"),
            Command::KillPane => f.write_str("pane.kill"),
            Command::Focus(d) => write!(f, "pane.focus-{}", dir_name(*d)),
            Command::FocusNext => f.write_str("pane.next"),
            Command::FocusPrev => f.write_str("pane.prev"),
            Command::FocusLast => f.write_str("pane.last"),
            Command::SwapNext => f.write_str("pane.swap-next"),
            Command::SwapPrev => f.write_str("pane.swap-prev"),
            Command::Resize(d, 1) => write!(f, "pane.resize-{}", dir_name(*d)),
            Command::Resize(d, n) => write!(f, "pane.resize-{} {n}", dir_name(*d)),
            Command::Zoom => f.write_str("pane.zoom"),
            Command::ToggleFloat => f.write_str("pane.float"),
            Command::Minimize => f.write_str("pane.minimize"),
            Command::RestoreMinimized => f.write_str("pane.restore"),
            Command::SnapFloat(s) => write!(f, "pane.snap-{}", snap_name(*s)),
            Command::LayoutNext => f.write_str("layout.next"),
            Command::LayoutSelect(p) => write!(f, "layout.select {}", p.name()),
            Command::WorkspaceNew => f.write_str("workspace.new"),
            Command::WorkspaceNext => f.write_str("workspace.next"),
            Command::WorkspacePrev => f.write_str("workspace.prev"),
            Command::WorkspaceLast => f.write_str("workspace.last"),
            Command::WorkspaceSelect(n) => write!(f, "workspace.select {n}"),
            Command::WorkspaceRename => f.write_str("workspace.rename"),
            Command::WorkspaceKill => f.write_str("workspace.kill"),
            Command::CopyMode => f.write_str("copy-mode"),
            Command::CopyModePageUp => f.write_str("copy-mode.page-up"),
            Command::Paste => f.write_str("paste"),
            Command::Palette => f.write_str("palette"),
            Command::Menu => f.write_str("menu"),
            Command::PaneRename => f.write_str("pane.rename"),
            Command::MaximizeToggle => f.write_str("pane.maximize"),
            Command::Keys => f.write_str("keys"),
            Command::Notifications => f.write_str("notifications"),
            Command::Tutorial => f.write_str("tutorial"),
            Command::AboutOpen => f.write_str("about.open"),
            Command::ReloadConfig => f.write_str("config.reload"),
            Command::SendPrefix => f.write_str("send-prefix"),
            Command::Quit => f.write_str("session.quit"),
            Command::Detach => f.write_str("client.detach"),
            Command::SessionNew => f.write_str("session.new"),
            Command::SessionNext => f.write_str("session.next"),
            Command::SessionPrev => f.write_str("session.prev"),
            Command::SessionSwitch(name) => write!(f, "session.switch {name}"),
            Command::SessionRename => f.write_str("session.rename"),
            Command::SessionRestore => f.write_str("session.restore"),
            Command::ThemeSelect(b) => write!(f, "theme.select {b}"),
            Command::ImageOpen(p) => write!(f, "image.open {p}"),
            Command::MarkdownOpen(p) => write!(f, "markdown.open {p}"),
            Command::FilesOpen(p) if p.is_empty() => f.write_str("files.open"),
            Command::FilesOpen(p) => write!(f, "files.open {p}"),
            Command::FileOpen(p) => write!(f, "file.open {p}"),
            Command::FileEdit(p) => write!(f, "file.edit {p}"),
            Command::FileOpenSystem(p) => write!(f, "file.open-system {p}"),
            Command::MonitorOpen => f.write_str("monitor.open"),
            Command::Task(t) if matches!(t.as_str(), "build" | "run" | "test") => {
                write!(f, "task.{t}")
            }
            Command::Task(t) => write!(f, "task {t}"),
            Command::GitOpen => f.write_str("git.open"),
            Command::NetworkOpen => f.write_str("network.open"),
            Command::UpdateOpen => f.write_str("update.open"),
            Command::GalleryOpen => f.write_str("gallery.open"),
            Command::SettingsExport => f.write_str("settings.export"),
            Command::SettingsImport => f.write_str("settings.import"),
            Command::SettingsOpen => f.write_str("settings.open"),
            Command::ClipboardOpen => f.write_str("clipboard.open"),
            Command::ClipboardClear => f.write_str("clipboard.clear"),
            Command::AgentOpen(p) if p.is_empty() => f.write_str("agent.open"),
            Command::AgentOpen(p) => write!(f, "agent.open {p}"),
            Command::AgentWith(a) => write!(f, "agent.with {a}"),
            Command::StartOpen => f.write_str("start.open"),
            Command::AgentResume(id) if id.is_empty() => f.write_str("agent.resume"),
            Command::AgentResume(id) => write!(f, "agent.resume {id}"),
            // By the name that says what it is.
            c if *c == crate::desktop::codex_local::any() => f.write_str("agent.codex-local"),
            Command::AgentExternal(n) => write!(f, "agent.external {n}"),
            Command::AgentInstall(n) => write!(f, "agent.install {n}"),
            Command::McpLogin(n) => write!(f, "mcp.login {n}"),
            Command::AgentUpdate => f.write_str("agent.update"),
            Command::AccountUse(a) => write!(f, "account.use {a}"),
            Command::AccountTask(t) => write!(f, "account.{t}"),
            Command::UsageOpen => f.write_str("usage.open"),
            Command::HarnessOpen(g) if g.is_empty() => f.write_str("harness.open"),
            Command::HarnessOpen(g) => write!(f, "harness.open {g}"),
            Command::HarnessBest(a) => write!(f, "harness.best {a}"),
            Command::AgentSwap(a) => write!(f, "agent.swap {a}"),
            Command::AuditOpen(id) if id.is_empty() => f.write_str("audit.open"),
            Command::AuditOpen(id) => write!(f, "audit.open {id}"),
            Command::CenterOpen => f.write_str("center.open"),
            Command::AgentWaiting => f.write_str("agent.waiting"),
            Command::PromptPrev => f.write_str("pane.prompt-prev"),
            Command::PromptNext => f.write_str("pane.prompt-next"),
            Command::CopyOutput => f.write_str("pane.copy-output"),
            Command::AskAgent(None) => f.write_str("pane.ask-agent"),
            Command::AskAgent(Some(cli)) => write!(f, "pane.ask-agent {cli}"),
            Command::Hints(k) if k.is_empty() => f.write_str("pane.hints"),
            Command::Hints(k) => write!(f, "pane.hints {k}"),
            Command::SearchAll(false) => f.write_str("search.all"),
            Command::SearchAll(true) => f.write_str("search.all --all-sessions"),
            Command::NotifyWhenDone => f.write_str("pane.notify-when-done"),
            Command::LayoutOpen(a) => write!(f, "layout.open {a}"),
            Command::LayoutSave(a) => write!(f, "layout.save {a}"),
            Command::QuickToggle => f.write_str("quick.toggle"),
            Command::WorkspaceSync => f.write_str("workspace.sync"),
            Command::PaneSync => f.write_str("pane.sync"),
            Command::SnippetRun(a) => write!(f, "snippet.run {a}"),
            Command::SshOpen(a) => write!(f, "ssh.open {a}"),
            Command::PaneRecord => f.write_str("pane.record"),
            Command::SessionLock => f.write_str("session.lock"),
            Command::ClockZone(z) => write!(f, "clock.zone {z}"),
            Command::SystemSuspend => f.write_str("system.suspend"),
            Command::SystemRestart => f.write_str("system.restart"),
            Command::SystemPowerOff => f.write_str("system.power-off"),
            Command::DisplayBrightness(d) => write!(f, "display.brightness {d:+}"),
            Command::DisplaysOpen => f.write_str("displays.open"),
            Command::SoundVolume(d) => write!(f, "sound.volume {d:+}"),
            Command::SoundMute => f.write_str("sound.mute"),
            Command::SoundRefresh => f.write_str("sound.refresh"),
            Command::SoundOpen => f.write_str("sound.open"),
            Command::BluetoothOpen => f.write_str("bluetooth.open"),
            Command::ProcessesOpen(a) if a.is_empty() => f.write_str("processes.open"),
            Command::ProcessesOpen(a) => write!(f, "processes.open {a}"),
            Command::PackagesOpen => f.write_str("packages.open"),
            Command::WebOpen => f.write_str("web.open"),
            Command::PkgRun(a) => write!(f, "pkg.run {a}"),
            Command::DevrootCreate => f.write_str("devroot.create"),
            Command::DevrootEnter => f.write_str("devroot.enter"),
            Command::WorktreeNew(t) if t.is_empty() => f.write_str("worktree.new"),
            Command::WorktreeNew(t) => write!(f, "worktree.new {t}"),
            Command::WorktreeOpen(n) if n.is_empty() => f.write_str("worktree.open"),
            Command::WorktreeOpen(n) => write!(f, "worktree.open {n}"),
            Command::WorktreeStart(n) => write!(f, "worktree.start {n}"),
            Command::WorktreeReview(n) if n.is_empty() => f.write_str("worktree.review"),
            Command::WorktreeReview(n) => write!(f, "worktree.review {n}"),
            Command::WorktreeRun(a) => write!(f, "worktree.run {a}"),
            Command::WorktreeAt(a) => write!(f, "worktree.at {a}"),
            Command::AgentDays => f.write_str("agent.days"),
            Command::PlansOpen => f.write_str("plans.open"),
            Command::PlansShow(id) => write!(f, "plans.show {id}"),
            Command::ReviewOpen(d) if d.is_empty() => f.write_str("review.open"),
            Command::ReviewOpen(d) => write!(f, "review.open {d}"),
            Command::ReviewSince(a) => write!(f, "review.since {a}"),
            Command::ReviewCommit(d) if d.is_empty() => f.write_str("review.commit"),
            Command::ReviewCommit(d) => write!(f, "review.commit {d}"),
            Command::ReviewTurn(d) if d.is_empty() => f.write_str("review.turn"),
            Command::ReviewTurn(d) => write!(f, "review.turn {d}"),
            Command::ReviewCheck(d) if d.is_empty() => f.write_str("review.check"),
            Command::ReviewCheck(d) => write!(f, "review.check {d}"),
            Command::ReviewFollow(d) if d.is_empty() => f.write_str("review.follow"),
            Command::ReviewFollow(d) => write!(f, "review.follow {d}"),
            Command::UndoOpen(d) if d.is_empty() => f.write_str("undo.open"),
            Command::UndoOpen(d) => write!(f, "undo.open {d}"),
            Command::ReviewSend(w, to) => write!(f, "review.send {} {to}", w.0),
        }
    }
}

impl Command {
    /// A short human description (for which-key and the palette).
    pub fn description(&self) -> String {
        let s = self.to_string();
        let name = s.split_whitespace().next().unwrap_or("");
        let base = COMMANDS
            .iter()
            .find(|c| c.name == name)
            .map_or("", |c| c.description);
        match self {
            Command::Resize(_, n) if *n > 1 => format!("{base} by {n}"),
            Command::LayoutSelect(p) => format!("{base}: {}", p.name()),
            Command::ThemeSelect(b) => format!("{base}: {b}"),
            Command::WorkspaceSelect(n) => format!("{base} {n}"),
            Command::SessionSwitch(name) => format!("{base} {name}"),
            Command::Hints(k) if !k.is_empty() => format!("{base}: {k}"),
            Command::SearchAll(true) => format!("{base}, in every session"),
            Command::LayoutOpen(n) => format!("{base}: {n}"),
            Command::SnippetRun(n) => format!("snippet: {n}"),
            Command::SshOpen(h) => format!("ssh {h}"),
            Command::McpLogin(n) => format!("Sign in to {n} for TermOS's agent, in the browser"),
            _ => base.to_owned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_listed_command_parses_and_round_trips() {
        for c in COMMANDS {
            let text = match c.arg {
                Some(a) => format!("{} {a}", c.name),
                None => c.name.to_owned(),
            };
            let cmd: Command = text.parse().unwrap_or_else(|e| panic!("{text}: {e}"));
            let again: Command = cmd.to_string().parse().expect("display parses");
            assert_eq!(again, cmd, "{text}");
            assert!(!cmd.description().is_empty(), "{text} has no description");
        }
    }

    #[test]
    fn a_models_name_can_have_spaces() {
        let command = "agent.external codex@local:org/m:My File.gguf";
        let model = Command::AgentExternal("codex@local:org/m:My File.gguf".into());
        assert_eq!(command.parse(), Ok(model.clone()));
        assert_eq!(model.to_string(), command);
        let any = Ok(Command::AgentExternal("codex@local:".into()));
        assert_eq!("agent.codex-local".parse::<Command>(), any);
        assert!("agent.external codex now".parse::<Command>().is_err());
        assert!("agent.codex-local org/m".parse::<Command>().is_err());
    }

    #[test]
    fn a_harness_goal_is_the_rest_of_the_line() {
        assert_eq!(
            "harness.open add a --verbose flag to `run`".parse::<Command>(),
            Ok(Command::HarnessOpen("add a --verbose flag to `run`".into()))
        );
        assert_eq!(
            "harness.open".parse::<Command>(),
            Ok(Command::HarnessOpen(String::new()))
        );
        assert_eq!(
            Command::HarnessOpen("fix it".into()).to_string(),
            "harness.open fix it"
        );
    }

    #[test]
    fn package_tasks_take_the_rest_of_the_line() {
        assert_eq!(
            "pkg.run remove podman termos-devroot --container".parse::<Command>(),
            Ok(Command::PkgRun(
                "remove podman termos-devroot --container".into()
            ))
        );
        assert!("pkg.run".parse::<Command>().is_err());
        for (text, cmd) in [
            ("worktree.new", Command::WorktreeNew(String::new())),
            (
                "worktree.new fix  the login",
                Command::WorktreeNew("fix the login".into()),
            ),
            ("worktree.open", Command::WorktreeOpen(String::new())),
            ("worktree.open fix", Command::WorktreeOpen("fix".into())),
            ("worktree.start fix", Command::WorktreeStart("fix".into())),
            ("worktree.review fix", Command::WorktreeReview("fix".into())),
            ("agent.days", Command::AgentDays),
            ("plans.open", Command::PlansOpen),
            (
                "plans.show 20261231-1",
                Command::PlansShow("20261231-1".into()),
            ),
            ("mcp.login linear", Command::McpLogin("linear".into())),
            (
                "mcp.login my tracker",
                Command::McpLogin("my tracker".into()),
            ),
            (
                "worktree.at merge /a b/c",
                Command::WorktreeAt("merge /a b/c".into()),
            ),
            ("review.open", Command::ReviewOpen(String::new())),
            ("review.open /a b/c", Command::ReviewOpen("/a b/c".into())),
            ("review.since main", Command::ReviewSince("main".into())),
            ("review.commit /a", Command::ReviewCommit("/a".into())),
            ("review.turn", Command::ReviewTurn(String::new())),
            ("review.check /a b", Command::ReviewCheck("/a b".into())),
            ("review.follow", Command::ReviewFollow(String::new())),
            ("review.follow /a b", Command::ReviewFollow("/a b".into())),
            ("undo.open", Command::UndoOpen(String::new())),
            ("undo.open /a b", Command::UndoOpen("/a b".into())),
            (
                "review.since main /a b",
                Command::ReviewSince("main /a b".into()),
            ),
            (
                "review.send 7 codex",
                Command::ReviewSend(PaneId(7), "codex".into()),
            ),
            ("pane.ask-agent", Command::AskAgent(None)),
            (
                "pane.ask-agent codex",
                Command::AskAgent(Some("codex".into())),
            ),
            (
                "worktree.run merge fix",
                Command::WorktreeRun("merge fix".into()),
            ),
        ] {
            assert_eq!(text.parse::<Command>(), Ok(cmd.clone()), "{text}");
            assert_eq!(
                cmd.to_string(),
                text.split_whitespace().collect::<Vec<_>>().join(" ")
            );
        }
        assert!("worktree.run".parse::<Command>().is_err());
        assert!("mcp.login".parse::<Command>().is_err());
        assert!("worktree.at forget /a".parse::<Command>().is_err());
        assert!("worktree.at merge ".parse::<Command>().is_err());
        assert_eq!(
            "harness.best claude:2,codex add retries".parse::<Command>(),
            Ok(Command::HarnessBest("claude:2,codex add retries".into()))
        );
        assert!("harness.best claude:2".parse::<Command>().is_err());
        assert!("worktree.open a b".parse::<Command>().is_err());
        assert_eq!(
            "packages.open".parse::<Command>(),
            Ok(Command::PackagesOpen)
        );
        assert!("devroot.enter now".parse::<Command>().is_err());
    }

    #[test]
    fn power_commands() {
        assert_eq!(
            "display.brightness -10".parse::<Command>(),
            Ok(Command::DisplayBrightness(-10))
        );
        assert_eq!(
            "display.brightness 25".parse::<Command>(),
            Ok(Command::DisplayBrightness(25))
        );
        assert_eq!(
            Command::DisplayBrightness(10).to_string(),
            "display.brightness +10"
        );
        for bad in [
            "display.brightness",
            "display.brightness 0",
            "display.brightness up",
            "display.brightness 200",
        ] {
            assert!(bad.parse::<Command>().is_err(), "{bad}");
        }
        assert_eq!("session.lock".parse::<Command>(), Ok(Command::SessionLock));
        assert_eq!(
            "sound.volume +5".parse::<Command>(),
            Ok(Command::SoundVolume(5))
        );
        assert_eq!(Command::SoundVolume(-5).to_string(), "sound.volume -5");
        assert!("sound.volume loud".parse::<Command>().is_err());
        assert!("sound.volume 0".parse::<Command>().is_err());
        assert_eq!("sound.mute".parse::<Command>(), Ok(Command::SoundMute));
        assert!("sound.mute now".parse::<Command>().is_err());
        assert_eq!(
            "clock.zone America/New_York".parse::<Command>(),
            Ok(Command::ClockZone("America/New_York".into()))
        );
        assert!("clock.zone ../../etc/shadow".parse::<Command>().is_err());
        assert!("clock.zone".parse::<Command>().is_err());
        assert!("system.suspend now".parse::<Command>().is_err());
    }

    #[test]
    fn arguments() {
        assert_eq!(
            "pane.resize-left 5".parse(),
            Ok(Command::Resize(Direction::Left, 5))
        );
        assert_eq!(
            "pane.resize-up".parse(),
            Ok(Command::Resize(Direction::Up, 1))
        );
        assert_eq!(
            "layout.select main-vertical".parse(),
            Ok(Command::LayoutSelect(Preset::MainVertical))
        );
        assert_eq!(
            "workspace.select 3".parse(),
            Ok(Command::WorkspaceSelect(3))
        );
        assert_eq!(
            "image.open /tmp/my photos/a.png".parse(),
            Ok(Command::ImageOpen("/tmp/my photos/a.png".into()))
        );
        assert_eq!(
            "markdown.open  notes/To Do.md ".parse(),
            Ok(Command::MarkdownOpen("notes/To Do.md".into()))
        );
        assert!("image.open".parse::<Command>().is_err());
        assert!("image.opener x".parse::<Command>().is_err());
        for bad in [
            "",
            "nope",
            "pane.zoom 1",
            "pane.resize-left 0",
            "pane.resize-left x",
            "layout.select",
            "layout.select spiral",
            "workspace.select",
            "pane.snap-diagonal",
            "pane.kill now please",
        ] {
            assert!(bad.parse::<Command>().is_err(), "accepted {bad:?}");
        }
    }
}
