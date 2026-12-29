# TermOS architecture

This is a living document. It describes the system we're building and is
updated whenever the design changes. "D-xxx" refers to entries in
[DECISIONS.md](DECISIONS.md) and "Mn" to milestones in
[ROADMAP.md](ROADMAP.md). Anything not built yet is described as *planned*.

**Current state (M1):** the hosted, tmux-style desktop works. That covers
the renderer, PTY panes, the window manager with floats, workspaces, the
palette, which-key, copy mode, config with hot reload, the tutorial and
notifications. Server and client run in one process; the socket arrives in
M3.

---

## 1. Goals and non-goals

**Goals**
- A desktop whose entire UI is a terminal and that feels like a GUI desktop: movable, resizable and overlapping windows, workspaces, a launcher, a command palette, notifications and built-in apps.
- High-end terminal graphics that degrade gracefully: truecolor, inline images, charts, animations, shadows and rounded borders.
- Developer-first: toolchains, editor, LSP/DAP, Git and containers are built in.
- AI-native: agents in windows, a strict permission model, local inference.
- One codebase that runs **hosted** (inside any terminal) and **bare metal** (Linux + DRM/KMS).
- Meet the performance budgets in §15.

**Non-goals**
- Writing a kernel, a display server, or GPU compositing (D-001).
- Checkpointing and restoring processes across reboots (D-011).
- Bare metal on anything but Linux. (Hosted mode runs natively on Windows since M3.5, D-035; WSL2 counts as Linux.)
- Being a general-purpose distro. The bare-metal base is an immutable appliance; general packages live in the dev rootfs (D-004).

---

## 2. Run modes

| | Hosted mode | Bare-metal mode |
| --- | --- | --- |
| Runs on | Any terminal on Linux, macOS, WSL2; Windows Terminal on Windows 10 1809+ (D-035) | Linux + Buildroot image, booting straight into TermOS |
| Frontend | Terminal client: escape sequences via crossterm | KMS client: pixels into a DRM framebuffer |
| Input | The terminal's input stream (keys, SGR mouse, Kitty keyboard protocol) | libinput + xkbcommon through libseat |
| Glyphs | Drawn by the host terminal | Our own font rasterizer (O-9), adjustable size |
| Images | Kitty → Sixel → iTerm2 → Unicode blocks/braille (§5.8) | Drawn natively as pixels |
| Packages/toolchains | Host package manager + mise | Debian dev rootfs + mise (D-004) |

Everything above the frontend is shared: server, window manager, shell, apps,
agents and models. A frontend is only a *client* of the server (D-007).

---

## 3. Process model

```
 ┌──────────────────┐  input ─▶          ┌───────────────────────────────────────────────┐
 │ terminal client  │◀─ frames ──────────│                 termos server                 │
 │ (hosted)         │                    │                                               │
 └──────────────────┘   Transport        │  shell/Desktop ─ wm ─ compositor ─ per-client │
 ┌──────────────────┐   M1: in-process   │        │          │                  diffs    │
 │ KMS client       │◀─ channel          │      apps       term: PTY + VT ──────────────┼──▶ child processes
 │ (bare metal)     │   or local socket  │   (in-process)                               │    (shells, nvim,
 └──────────────────┘                    │      ai: agent loops ─ permission engine ────┼──▶  CLI agents …)
 ┌──────────────────┐                    │                                               │
 │ headless client  │◀───────────────────│  JSON-RPC control API ◀── termos CLI, scripts │
 │ (tests)          │                    │                       ◀── out-of-process plugins
 └──────────────────┘                    └───────────┬──────────────────────┬────────────┘
                                                     │ OpenAI-compatible    │ stdio / HTTP
                                                     ▼ HTTP                 ▼
                                   ┌───────────────────────────┐   ┌──────────────────────┐
                                   │ termos models serve       │   │ MCP servers           │
                                   │ (router) ─▶ llama-server, │   │ sandboxed tool procs  │
                                   │   Python sidecar, …       │   │ (bwrap + landlock)    │
                                   └───────────────────────────┘   └──────────────────────┘
```

**Processes**
- **`termos`:** with no arguments it connects to the default server, spawning one if needed, and attaches a terminal client to the session `main` (D-029). Other subcommands (`new`, `attach`, `ls`, `msg`, …) are short-lived clients of the same server.
- **`termos server`:** the daemon, one per user per socket name (like tmux `-L`). It owns all sessions, panes and their programs (D-030, D-032).
  - It is started on demand with null stdio, calls `setsid`, and stops when its last session ends or on `kill-server` / SIGTERM, saving snapshots first (D-033).
  - On Windows it starts without a console window, in its own process group and outside the starting terminal's job, and treats console close, logoff and shutdown events like SIGTERM (D-037). A hidden top-level window also hears `WM_ENDSESSION` (console events miss logoff and shutdown once user32 is loaded) and holds Windows back, up to five seconds, until the snapshots are written (D-107).
  - One server holds many sessions (one `Desktop` each). Each session can be shown by many clients; each client has its own overlays (palette, prompts, which-key).
- **PTY children:** anything that runs in a terminal window. On Windows they run in a ConPTY pseudo-console (D-039).
- **`termos models serve`:** a separate process (D-021) so inference can't crash or bloat the desktop. It manages backend worker processes.
- **MCP servers and agent tool executions:** spawned inside the sandbox (§11).
- **Out-of-process plugins:** launched by the server from their manifest, or connecting on their own (§9).

---

## 4. Crate map

| Crate | Responsibility | First milestone |
| --- | --- | --- |
| `termos-render` | `Grid`/`Cell`/colour, frame diffing, themes, capability detection, the terminal encoder, the software rasterizer (feature `raster`) | M1 |
| `termos-core` | tokio event loop and frame scheduler, in-process bus, `Transport`, protocol, config, paths; masking of secrets and the answers about trusted repositories (D-131); a project's rules and skills for agents, and what is taken out of others' text before a model reads it (`rules`, `skills`, `for_models`, D-154); layout files, saved commands, SSH hosts and the recording format (D-120); the list of every agent (`agents`, D-144); how an agent stands, as clients are told (`status`, D-145) | M1 |
| `termos-term` | PTY spawning/resizing, `VtBackend` over alacritty_terminal, blitting VT cells into the grid | M1 |
| `termos-wm` | Window tree, floating + tiling layouts, workspaces, z-order, hit testing, composition of window chrome | M1 |
| `termos-shell` | `Desktop` state, the session server (socket, sessions, clients, control API), key tables, command palette, which-key, status bar, copy mode, notifications, tutorial, snapshots, plugin host | M1 |
| `termos-apps` | Built-in apps on the in-process `App` trait: image and markdown viewers, file manager, system monitor, clipboard manager, settings; network, Bluetooth, sound, displays and the gallery (D-126, D-128) | M4 |
| `termos-devkit` | mise-backed toolchains, Neovim/Helix + LSP/DAP, dev rootfs, the package manager app, Git/build panels | M5 |
| `termos-ai` | Providers, agent loop, tools, permission engine, sandbox, audit, MCP, secrets | M6 |
| `termos-models` | HF adapter, fit estimation, inference backends, OpenAI-compatible router | M7 |
| `termos-image` | Buildroot external tree, image build driver, QEMU boot tests (std-only, used by `xtask`) | M8 |
| `termos-cli` | The `termos` binary: server, clients, every subcommand | M0 |
| `termos-plugin` | Plugin protocol types and a blocking Rust SDK (D-034); WIT definitions for widgets later (M4) | M3 |
| `termos-hw` | CPU, GPU, memory, temperature, disk, network and process readings (sysinfo plus sysfs and NVML probes, D-050), shared by the system monitor and models; batteries, USB drives and their events, sound outputs (D-124, D-128) | M4 |
| `termos-center` | The command center: its window, the data it gathers and the sampler that records the machine's load in the journal (D-093); the usage app of every AI account (D-097); the start page and the download it begins (D-153) | M10 |
| `termos-harness` | The coding harness: plans of typed tasks, routing to tiers and backends, Claude Code and Codex headless and TermOS's agent unattended, the run with its fallbacks and hand-off log, and its window (D-100) | M11 |
| `xtask` | Repo automation: `ci`, `check-todos`, `todos` | M0 |

**Dependency direction.** These are the edges we intend. There are no cycles, and a
crate never depends on one listed above it.

| Crate | May depend on |
| --- | --- |
| `termos-cli` | everything below. It wires the window factories from apps, ai and devkit into the shell. |
| `termos-shell` | wm, term, apps, plugin, hw (battery, brightness, drives: D-124), core, render |
| `termos-center` | ai, models, devkit, hw, core, render. The `termos` binary opens its windows through the launcher. |
| `termos-harness` | ai, devkit, core, render. The binary gives it the CLIs (through the shims' logic) and opens its window through the launcher. |
| `termos-ai` | term (PTY-backed `run_command`), core, render. It reaches `termos-models` only over HTTP. |
| `termos-devkit` | term, core, render |
| `termos-apps` | hw, core, render |
| `termos-models` | hw, core |
| `termos-wm`, `termos-term` | core, render |
| `termos-hw` | (system crates only) |
| `termos-core` | render |
| `termos-render` | (leaf) |
| `termos-plugin` | (leaf: serde only, so plugins stay small) |
| `termos-image` | build tooling; not linked into `termos` |

The in-process `App` trait (§9) lives in `termos-core`. That lets apps,
agents and devkit panels each provide windows without depending on the shell.
Agent windows reach the desktop through `termos_core::app::Launcher`, which
the `termos` binary gives the server (D-059), so the shell never depends on
termos-ai.
Frontends depend only on `termos-render` and `termos-core`, which keeps the
client small.

---

## 5. Rendering pipeline

```
sources ──▶ compose (per client) ──▶ Grid ──▶ diff vs last-sent Grid ──▶ encoder ──▶ output
 PTY VT grids                          │                                   terminal: escape seqs (sync update)
 app ratatui buffers                   └── same Grid feeds ──────────────▶ KMS: rasterize changed cells
 plugin surfaces, shell chrome
```

### 5.1 Cell model
A `Cell` holds:
- a grapheme cluster, stored inline for the common short case;
- a display width (1, or 2 with a continuation cell);
- `fg`, `bg` and underline colour;
- attribute flags: bold, dim, italic, underline style, blink, reverse, hidden, strikethrough;
- a link id (D-118): an index into the `LinkTable` of the grid the cell is in (0: none). Programs' links (OSC 8) with `http`, `https`, `mailto` or `file` addresses are kept; TermOS's own anchors are not. Each client's table goes on from frame to frame and never reuses an id for another address, so the diff compares ids like the style; frames carry the table when it changed, and the terminal encoder writes linked runs inside OSC 8 (`[ui] links`).

Colours are `Default | Indexed(u8) | Rgb(u8,u8,u8)`. The terminal default is
kept as its own value so transparent or themed terminal backgrounds still work.

### 5.2 Sources
- **PTY windows:** the VT grid from `alacritty_terminal` (D-008).
- **Built-in apps and shell overlays:** ratatui buffers (D-009).
- **Plugin windows:** cells sent over JSON-RPC.
- **Images:** placed as objects (§5.8), not as cells.

### 5.3 Composition
For each attached client, at its size:
1. Desktop background: the wallpaper where the active workspace has no tiled panes (D-089): shortcuts down the left, the logo at the bottom right, a pattern or a picture (through the image layer).
2. The tiled layer of the active workspace.
3. Floating windows, bottom to top.
4. Drop shadows. With truecolor, the cells under a floating window's offset rectangle are blended toward the theme's shadow colour; otherwise a dim attribute is used.
5. Borders and title bars, drawn with the configured box characters. The focused window's title bar is filled with the accent (a gradient for truecolor clients, D-088), with the app's icon, or a spinner while the app is busy (D-090), before the title.
6. Overlays: palette, which-key, menus, toasts; the splash for a client that just attached (D-089).
7. The cursor.

Each window is clipped to its rectangle, and occluded regions are never drawn.

### 5.4 Damage tracking (two levels)
1. **Source damage.** Each window reports dirty rows (from alacritty's damage API or the app's redraw flag). A clean window whose geometry hasn't changed is not recomposed.
2. **Output damage.** The new grid is diffed against the last grid sent to *that* client, producing row spans. The encoder emits the shortest cursor moves and SGR changes. A full redraw happens only on attach, resize or theme change.

Snapshot tests assert both levels. For example, a single echoed character must produce output for exactly one cell.

### 5.5 Frame scheduling (D-026, D-028)
Rendering is event-driven, with no fixed tick.
- Any change marks the desktop dirty.
- A small change (keys, mouse, typing echo, or under 4 KB of pane output since the last frame) is drawn **immediately**.
- During an output flood (`cat` of a huge file), PTY output is parsed continuously but drawn at most once per 8 ms. The reader's bounded channel slows the child instead of buffering without limit. The server reads output for 8 ms at a time and then lets keys, clients and timers have their turn (D-146).
- A pane somebody waits for (`pane.wait`, §7) is looked at once after each burst of its output; the others never.
- Output from panes that aren't visible updates their VT but never triggers a redraw.
- While idle no timers are armed, except the optional once-a-minute status clock. Which-key, toast and sync-update timers exist only while active.
- Animations (M4) will register short-lived tickers that stop when they finish, and a reduced-motion setting will disable them.

### 5.6 Terminal encoder
- crossterm handles raw mode, the alternate screen and the terminal size. The client writes the mouse, bracketed-paste, focus and Kitty keyboard modes itself.
- **Input (D-102):** one decoder (`termos_core::input::decode`) handles keys, mouse and focus reports and pastes on every platform. It drops late query replies, and timeouts settle a lone ESC or a cut-off sequence. A reader thread blocks on stdin (Unix) or on the console in VT input mode (Windows); it costs nothing while idle.
- Each frame is one buffered write wrapped in synchronized-update brackets (DEC mode 2026) when the terminal supports them.
- Colours are downsampled truecolor → 256 → 16 according to the client's capabilities.

### 5.7 Capability detection (D-043)
1. **Environment heuristics:** `COLORTERM`, `TERM`, `TERM_PROGRAM`, `KITTY_WINDOW_ID`, `WT_SESSION`, `COLORFGBG`, `SSH_CONNECTION`, and whether we're inside tmux or screen. `TERMOS_COLOR`, `TERMOS_SYNC`, `TERMOS_GRAPHICS` and `TERMOS_REDUCED_MOTION` override.
2. **Active queries** (`termos_render::probe`), sent at attach as one batch terminated by DA1: terminals answer in order, so the DA1 reply marks the end. The client reads stdin directly for up to 200 ms (800 ms over SSH); keys typed meanwhile are passed on. On Windows it reads the console in VT input mode (D-102). `TERMOS_PROBE=0` skips it. The batch:
   - XTVERSION (`CSI > q`);
   - the Kitty graphics query (`APC G a=q`);
   - DECRQM `?2026`;
   - the Kitty keyboard query (`CSI ? u`);
   - cell and text-area pixel size (`CSI 16 t`, `CSI 14 t`);
   - the background colour (OSC 11, for the `auto` theme);
   - whether it shows programs' status (`OSC 7501 ; ?`, D-145; not sent to VTE before 0.54, which prints it);
   - DA1 itself, whose attribute 4 means Sixel.

The result is `Caps` v2 (graphics, pixel sizes, background, terminal name,
`in_tmux`, `remote`, `reduced_motion`), sent in the client's `Hello`.
`termos debug caps --raw` shows it and the raw replies, which become test
fixtures.

### 5.8 Graphics fallback ladder (D-047, D-048)
Kitty graphics → Sixel → iTerm2 inline images → Unicode quadrant blocks
(2×2 pixels per cell, two colours) → braille (for line art and charts).

Images come from apps (`App::images`) and from programs in panes (Kitty
graphics and Sixel, intercepted before the emulator and anchored to their
text). For each client and image the desktop decides how to show it:
- **Blocks** are drawn into the cell grid, so windows and overlays cover them without any special handling.
- **Pixels only (D-090):** an app may mark an image `pixels_only` when it has drawn a text version beneath (the monitor's braille CPU chart). Where the image shows in pixels the cells beneath are cleared; where it would be blocks it is skipped and the text stays.
- **Kitty** gets one placement per visible piece: the image minus the floats above it and the palette and which-key boxes, each a crop of a single upload.
- **Sixel and iTerm2** can't be partly covered. They're used only for an image that is wholly visible, not on the last row, while nothing moves; otherwise the visible pieces are drawn as blocks. We choose correctness over fidelity.
- The server uploads each image once per client and size; the client encodes and draws pixel images after the cells. A Sixel or iTerm2 image that moves is painted over by poisoning the client's previous grid, so the next diff redraws those cells.
- The KMS console takes Kitty placements and draws them as pixels itself (D-105).

### 5.9 KMS console (M8, D-073)
- **A client:** `termos --kms` (termos-cli's `kms` feature, Linux) attaches to the server like the terminal client and draws its frames itself. It consumes the same `Grid` spans and rasterizes the changed cells on the CPU (`termos_render::raster`) into a framebuffer; two DRM dumb buffers take turns, each copied only the rows it missed (as up to eight bands of rows, so a change at the top and one at the bottom do not copy the screen between them), and are shown with page flips. The console logs its input→frame times (D-019's measure: to asking for the flip) every 100 keys. No GPU code: any KMS driver works.
- **A terminal's jobs (D-105):** pictures arrive as Kitty placements and are blended over the cells as pixels; the last copied text stays in memory for Ctrl+Shift+V / Shift+Insert; the bell flashes a frame round the screen for 150 ms (a timer only while it shows).
- **Glyphs:** swash from the configured font (built in: DejaVu Sans Mono), a cache of cell-sized coverage masks, box drawing, blocks and braille drawn from geometry; the size is adjustable (Ctrl+= / Ctrl+-) and scaled for the screen's density.
- **Devices:** libseat for the display and input devices (VT switches give them up and take them back), libinput and XKB for the keyboard and mouse; the hardware cursor for the pointer.
- **Damage:** only changed cells are repainted, and only their rows are copied out.
- **The lock screen (M13d, D-124):** the console draws it into pixels of its own (the clock, the date, a password field), sends the server nothing while it shows, and refuses VT switches (`termos system vt-lock` sets `VT_LOCKSWITCH` too). It locks on `ServerMsg::Lock`, the lock key, `[lock] after-minutes` without input, the lid (libinput's switch) and before suspending (`ServerMsg::Suspend`), and a file in the runtime folder keeps it locked across restarts. Passwords are checked by `sudo termos system check-password` (sha512crypt against `/etc/shadow`) on a thread, with longer waits after three failures. The console also owns the brightness keys and, on battery, idle suspend: deadlines, not polls; none without a battery. While an agent is in the middle of a turn (`ServerMsg::KeepAwake`) it does not suspend for want of input, for `[power] agent-hours` (2) at most; a low battery and the lid still do (D-142, D-145).
- **Several displays (M13e, D-127, D-128):** every connected display is driven, in the order and modes `[[kms.display]]` gives (`kms/outputs.rs`: primary first, preferred mode, text sized for each display's density). In `extend` mode (the default) the first display is the console's own client of the session and each further one opens a client of its own whose `Caps.own_workspace` gets it a workspace of its own (§6); in `mirror` mode the first display's changed rows are copied to the others. The pointer moves across them left to right and the keys follow it; the lock screen covers all of them. udev's DRM hotplug events (the drive watcher's netlink socket) and `ServerMsg::Reconfigure` after a config reload make it plan again; a display that goes says `ClientMsg::Bye`, and the console starts again if the first one goes or mirror and extend switch.
- **Media keys (D-128):** the volume keys become `sound.volume ±5` and `sound.mute` (`ClientMsg::Command`); `[kms] audible-bell` also beeps through PipeWire's `pw-play`.

---

## 6. Window manager

```
Server
 └─ Session  "main"                        ← what clients attach to
     └─ Workspace 1..n                     ← virtual desktops
         ├─ Tiling tree: Split{dir, ratios} | Tabs | Stack  → Window leaves
         │                layout per workspace: master-stack | grid | bsp | manual
         └─ Floating layer: [Window + rect] in z-order
Window = { id, title, source: Pty | App | Plugin | Agent, state: normal | minimized | maximized | fullscreen }
```

- **Z-order:** the tiled layer sits below the floating layer. Focusing a floating window raises it. Overlays and notifications are always on top.
- **Input routing:** decoded input goes, in order, to:
  1. open shell overlays (prompts, menus, the palette, which-key);
  2. global bindings;
  3. the focused window. Keys are re-encoded in the mode the child asked for: legacy or Kitty keyboard protocol. Repeats, releases and alternate keys come from the outer terminal, which the client asks for them only while the focused program wants them (D-103); a release goes to the pane that got the press.
- **Mouse (D-085):**
  - SGR mouse reporting (1006) with motion tracking (1003).
  - Hit tests run top-down. Dragging a title bar moves the window; dragging an edge or corner resizes it; clicking focuses; the wheel scrolls scrollback.
  - When a child has enabled mouse reporting, events inside its content are forwarded with translated coordinates, in the child's encoding; Shift keeps them for TermOS.
  - **Menus** (`termos_shell::menu`): the TermOS menu behind the status line's start button (and prefix `Enter`, the `menu` command), and context menus on a right-click in a pane, on a floating title bar or on a tab. A menu is a stack of levels; the pointer selects, an item with a submenu opens it beside, a press runs an item and a press elsewhere closes. Every item is a named command and shows its key. Menus are per client and take all input while open.
  - **Hover:** each client keeps what the pointer is over (a menu row, a window button, a status-line target); a motion event redraws only when that changes, so a still or slowly moving pointer costs nothing.
  - **Double clicks** (two presses on one cell within 400 ms): a floating title maximizes or restores (the size before is remembered), a tab opens its rename prompt. The palette and the key list take clicks and the wheel; the status line has `+` (new workspace) and a clickable message (the notification center).
- **Clients and workspaces:** a session's clients share its active workspace and its size (the smallest client's, or the latest's), as tmux's do. A client whose capabilities say `own_workspace` (a further display of the console in extend mode, D-128) gets a workspace no other display shows, and its own size; the desktop swaps them in while it handles that client, and switching to a workspace another such display shows swaps the two.
- **Snapping:** drag a window to a screen edge or corner to get halves or quarters; snap commands do the same from the keyboard. Minimized windows go to a task strip in the status bar.
- **Commands:** every action is a named command, such as `pane.split-right`, `pane.resize-left 5` or `layout.select tiled`. Commands can be bound in config, run from the palette (Ctrl+Space or prefix `:`, fuzzy-matched) and called over JSON-RPC (`termos msg pane.split-right`). The which-key overlay lists the bindings available after the prefix.
- **tmux-style keys (D-023):** prefix `C-b`, then tmux's default keys (`%`, `"`, arrows, `z`, `x`, `c`, `n`, `p`, `0`–`9`, `[`, `]`, …), plus TermOS keys for floats (`f`, `F`, `m`, `M`). Resize keys repeat without the prefix for `repeat-time-ms`. A TermOS *workspace* is a tmux *window* (a tab in the status line); a *pane* is a tmux *pane*.
- **Tiling (D-024):** tmux-style panes separated by one-cell lines, sized by weights that respect each subtree's minimum extent. Presets are even-horizontal, even-vertical, main-vertical (master-stack), main-horizontal and tiled (grid). Splits that wouldn't fit are refused.
- **Copy mode:** vi motions over the scrollback, selection, search, and yank to the paste buffer and the system clipboard (OSC 52). The mouse wheel and drag-select use it too. Where the shell marks its commands, `[`/`]` jump between prompts and `o` copies one command's output (D-116).
- **Links and paths (D-118):** Ctrl+click (Ctrl+Shift over a program that reads the mouse) opens a program's link or what `termos_term::links` finds under the pointer in the rows in view: web and email addresses, paths that exist (with `:line[:col]`), git hashes, IP addresses. Holding Ctrl underlines it. Web and mail addresses open on the client's machine (`ServerMsg::Open`), or are copied on the console and over SSH; paths open in TermOS (`file.edit PATH:LINE[:COL]` at the line). Hint mode (`pane.hints`, prefix `u`) labels every match in view to open, copy or paste. The search across panes (`search.all`, prefix `/`) searches every terminal pane's history and screen on a thread and lands in copy mode at the match.
- **Workspace tools (D-120):**
  - **Layout files** (`termos_core::layouts`; `layout.open`, `layout.save`, `termos layout`) describe workspaces as panes split one from another. One function, `Desktop::build_workspace`, builds them, and worktree workspaces too.
  - **The drop-down terminal** (`quick.toggle`, prefix `` ` ``) is one full-width float per session; hiding it minimizes it, and it moves to the workspace it is shown on.
  - **Typing into several panes:** keys and pastes into a pane of the session's sync set (`workspace.sync`, prefix `S`; `pane.sync`) go to every pane in it, encoded per program.
  - **Saved commands** (`[[snippets]]`) fill their parameters through status-line prompts and are pasted.
  - **SSH hosts** from `~/.ssh/config` open `ssh HOST` panes.
  - **Recordings** (`pane.record`, prefix `R`) write the pane's output as asciinema v2 (`termos_core::cast`); `termos play` plays one back.
- **Attention (D-115, D-116):** a pane whose agent needs the user (its CLI's hook, or a program's OSC 9/99/777 notification) rings in the warn colour (`compose`'s per-pane ring style over the focus colour, and a float's border) and shows a `● needs you` badge; its tab gets a sign (needs you, failed, finished, at work with how far it is: `termos_render::icons::Mark`, in every icon set), the status line counts who needs the user out of sight, and a toast, a notification-center entry and, where the terminal shows them, a system notification (`ServerMsg::Notify`) follow. A finished turn only marks its tab (`✓`) and the center. Input to the pane clears it, and so does the end of the agent's command (OSC 133 `D`, its exit, or the shell in front again).
  - **What programs say themselves (OSC 7501, D-145):** working, blocked, done, failed or idle, with progress and a line of text, parsed by `termos_term::program_status` and shown the same way (`desktop/reported.rs`). A pane's program calls the user at most every 3 s. `working`, `blocked` and `idle` end with the shell's next prompt, a full reset, or the program itself.
  - `agent.waiting` (prefix `j`) goes to the first agent of the list (§11), in any session of the server: one that asks, one that failed, one that finished unseen; of each, the one waiting longest. A command that ran `[notifications] long-command` seconds and finishes where no client is looking marks its tab `✓`, or `✗` when it failed (`Need::Failed`), with a toast and a center entry; a failure also as a system notification (D-118). `pane.notify-when-done` asks for the next one whatever its length.
- **PTY resize:** resizing a terminal window issues `TIOCSWINSZ`, which sends SIGWINCH to the child.
- **Multiple clients:** when clients of different sizes attach, the session size follows `latest` (default), `smallest` or `largest`, as tmux's `window-size` does.

---

## 7. IPC and protocol (D-007, D-010, D-031)

- **Transport:** frontends see a `ClientEnd` (two channels). It is backed either by the server directly, in-process (tests, embedding), or by a local socket. Everything above `termos_core::local` (D-036) is the same on every platform:
  - **Unix:** a Unix socket at `$XDG_RUNTIME_DIR/termos/<server>.sock`, in a 0700 directory that is owner-checked, falling back to `$TMPDIR/termos-<uid>/`; the socket itself is mode 0600.
  - **Windows:** a named pipe `\\.\pipe\termos-<hash of the runtime directory>-<server>`, whose DACL admits only the current user (a plugin's gate also that plugin's container, §11) and which rejects remote clients.
  - `-L NAME` picks the server by name and `-S PATH` by path (a pipe path on Windows).
- **Gates (D-166):** `termos_shell::server::gate`. Whoever reaches the session's socket can start programs outside, so it is in no sandbox. Each sandboxed program gets an endpoint of its own instead, `<runtime>/gate/<pid>-<n>.sock` (a pipe on Windows), which says as whom it speaks:
  - **a plugin's** takes `hello` as `plugin` with that plugin's token (§9), on every system;
  - **an agent window's** (`gate.open`, asked for from outside by `termos agent external` and gone with that connection) takes `hello` as `control` and the methods listed in `gate::admit`: what reads panes, masked and as `[agents.termos-mcp]` allows, and what the window's hooks report. The pane, CLI, account and folder of a report are the gate's, never the sender's; a method that is not listed is refused, so a new one is closed until somebody adds it. The folder also counts for what is opened from there and for a restored window (`Desktop::box_begins`), or an agent could name the home folder and be let write there next; so does the preset, as another one of the same CLI can be without a sandbox.
  - **What a session starts again** is typed into a shell outside. The command line of a program in a process namespace below the server's is not saved (it can call itself `vim -c '!…'`), and nothing with a control character in it is typed.
- **Authentication:** the server checks the peer's identity and rejects anyone else with error `-32003`: the uid on Unix (`SO_PEERCRED` / `getpeereid` through `UnixStream::peer_cred`), the user SID of the client's process on Windows. On Windows the client also checks the server process's SID before sending anything, against pipe-name squatting (D-036).
- **Handshake:** every connection's first line is a JSON-RPC request:
  - `hello {version, kind: frontend | control | plugin, client, session?, create?, token?, cwd?}`.
  - The reply is `{version, server, pid, session}`, or an error: `-32001` version mismatch, `-32004` no such session, `-32003` forbidden.
- **Frontend stream:** after the reply, frames are a little-endian u32 length plus a postcard body (at most 16 MiB). These are the serde types in `termos-core::proto`:
  - Server → client: `Frame(FrameUpdate { cols, rows, clear, spans, cursor, images, links })`, `ImageData { id, chunk, last }`, `ImageFree { id }`, `Clipboard`, `Bell`, `Notify { title, body }` (a system notification, which the client writes as its terminal's OSC 9, 99 or 777, D-116), `Open { url }` (a web or mail address the client opens with `xdg-open`, `open` or `explorer`, D-118), `Lock` and `Suspend` (the image's console locks, and suspends after locking; a terminal client ignores both, D-124), `Reconfigure` (the config was reloaded: the console plans its displays again, D-128), `Status` (the most urgent agent of the session it shows and of those no other client shows: its state, kind of question, progress and a name, never its texts; the client writes it as OSC 7501 where its terminal knows that, and takes it back when it leaves) and `KeepAwake` (an agent works; for the console; D-145), `KeyboardFlags`, `Title`, `Detached { session }`, `Exit { reason }`. `images` is the client's whole placement list and `links` its whole link table, each sent only when it changed.
  - Client → server: `Hello { version, caps, cols, rows }` (first), `Key`, `KeyDetail`, `Mouse`, `Paste`, `Resize`, `Focus` (also from a console that locks or unlocks, D-135), `Command` (a desktop command from the console's own keys) and `Bye` (a display unplugged, D-128).
  - **Backpressure:** a client gets its next frame only after the previous one was written to it (D-032).
  - **Versions (D-043):** frontends speak protocol 8; control clients and plugins speak JSON-RPC version 1. Each is checked in the `hello` for its kind of connection.
- **Control stream:** newline-delimited JSON-RPC 2.0 (lines up to 4 MiB). It's used by `termos msg …`, `termos ls` and the other subcommands, and by scripts. The v1 methods:
  - server: `server.info`, `server.kill`, `config.reload`;
  - sessions: `session.list/new/kill/rename/restore/saved`;
  - clients: `client.list/detach`;
  - panes: `pane.list/focus/send-text/send-keys/kill`, `pane.wait` (below), `pane.read` (text, and the last command's line, output and status, D-116), and for `tos`: `pane.command` (a named command on a given pane), `pane.open` (a program in a new split or float: `keep` it when the program has ended, leave the `focus` where it is, more `env`, a `log` of its output as a run), `pane.rename`. `pane.list` says how an agent or a reporting program stands (`status`), and how a kept pane's program ended;
  - agents: `agent.event` (what the coding CLIs' hooks report through `termos agent event`: needs you, done, working, started, ended, with the conversation's id; D-116; it answers whether turns are kept and which panes still run an agent), `agent.running` (that alone), `agent.ask` (a permission request or question, whose hook may wait for the user's answer, §11), `agents.list` (the list of §11 without titles, texts and ids), `agent.not-kept` (a turn whose files could not be kept, for the log; D-141);
  - the clipboard: `clipboard.copy`, `clipboard.get` (the newest entry);
  - other: `notify.send`, `command.run`, `plugin.list`, `gate.open` (above).
  - Every named command and plugin command is also a method of its own name.
  - **Replies that wait** (`termos_shell::held`): a request can be kept and answered when something happens, at its limit (one of the server's deadlines, no timer of its own) or when the server stops. It goes when its client goes. At most 64.
  - **`pane.wait` (D-146)** waits for `exit`, for a `command` of a shell that marks its commands (by the block `pane.send-text` names), for a `text` (a regular expression over lines with keys masked, whose size and time are bounded), or for an `agent` to finish or ask. It says so when the program asks for a password. In a pane opened with `keep`, only the program's end counts, not marks it prints. Panes that stay: 8 for each pane they were opened from; one that was read makes room for the next. The statuses of the last 64 panes that closed stay known.
  - **What comes from the socket does not type into a pane whose agent asks the user** (`Desktop::for_control`, D-144), from `pane.send-text` to `paste` and `snippet.run`; and no method answers such a question.
  - Event subscriptions (`subscribe`) are not built: nothing needs them yet (the agents of M6 run inside the server).
- **Plugin stream:** JSON-RPC as well; see §9 and D-034.
- **Inside panes:** `TERMOS=<socket>,<server pid>,$<session id>` lets CLI commands run in a pane find their server and session, and `TERMOS_PANE` names the pane.
- **`tos` (D-084, D-085):** the `termos` binary answers to the name `tos` as well. The server keeps a `tos` link to itself in `<data>/bin` (a symbolic link on Unix; a hard link, else a copy, on Windows, remade when the executable changes) and puts that folder first on every pane's `PATH`, so one command works in every shell on every OS. Its verbs act on the calling pane through the methods above; anything else is a `termos` subcommand. Guide: [docs/tos.md](docs/tos.md).
- **Over SSH:** `ssh -t host termos` runs a client on the remote host and attaches to (or starts) that host's server; detaching leaves everything running there. Later, a local client could attach to a remote server through a forwarded socket so that local capabilities such as Kitty graphics apply; the protocol is transport-agnostic.

---

## 8. Configuration, themes, persistence

- **Configuration:** `$XDG_CONFIG_HOME/termos/config.toml`, plus `themes/*.toml`.
  - Validation errors point at the exact span.
  - Hot reload uses `notify` with debouncing. An invalid edit keeps the last good config and posts a notification with the error.
  - `termos config check` validates without running.
- **Themes (D-044):** semantic tokens such as `fg`, `accent`, `border`, `status-*` and `overlay-bg` from which every style is derived. Presets dark, light and high-contrast; `[theme] base = "auto"` follows each client's terminal background (OSC 11, then `COLORFGBG`). Themes are per client; `theme.select` switches one. Programs asking for default colours (OSC 10/11) get the terminal's.
- **Motion (D-042, D-045):** `[ui] animations` and `reduced-motion`; never over SSH. The splash on attach (`[ui] splash`) and the spinners of busy windows follow the same rule (D-089, D-090).
- **Icons and gradients (D-087, D-088):** `termos_render::icons` has one-cell glyphs per icon set (`[ui] icons = "unicode" | "nerd" | "ascii" | "none"`). Each client's `Theme` carries its icon set and whether it gets gradients (`[ui] gradients`, only for truecolor clients). `Theme::sheen` makes gradients that keep their text's contrast; `Theme::paint` falls back to the flat theme colour.
- **Wallpaper (D-089):** `[ui] wallpaper = "pattern" | "none" | <picture path>`; a picture is decoded on its own thread, which wakes the desktop through the PTY event queue.
- **Start (D-091):** `[ui] start = "desktop"` (the default) floats each new session's and workspace's first terminal over the wallpaper; `"terminal"` tiles it full screen. Restored sessions keep their saved layout.
- **Graphics:** `[graphics] protocol = "auto" | "kitty" | "sixel" | "iterm2" | "blocks"`.
- **Links and hints (D-118):** `[ui] links` (programs' links passed to the outer terminal), `[hints] alphabet`, `[notifications] long-command` (seconds; 0: off).
- **Workspace tools (D-120):** `[quick] height` and `key`, `[record] dir`, `[[snippets]]`; layout files in `<config>/layouts/` and a project's `termos.toml` (`[layout.NAME]`, `[[snippets]]`).
- **Files and processes (D-122):** `[files] bookmarks` and `two-pane`, `[processes] confirm`; open-with choices in `<state>/open-with`.
- **Clipboard:** `[clipboard] history` (entries kept in memory, default 50; 0 keeps none).
- **Widgets:** `[widgets.<name>]` for WASM status-line widgets (§9, D-051).
- **Agents (§11):** `[agents]` (providers, profiles, MCP servers, external agents) and `[secrets] store`; keys are named (`keyring:<name>`), never written.
- **Settings app:** writes config.toml itself (toml_edit, comments kept), only after the result parses as a config.
- **Network app (D-081):** links from `termos_hw::net` (sysfs and `sysinfo`); on images, Wi-Fi through iwd's D-Bus interface (zbus), networks saved as iwd's files through `termos system wifi-add`, the passphrase on its standard input.
  - **Bluetooth (D-128),** its second page: BlueZ over zbus (power, scan, pair, trust, connect, forget). While the page is open TermOS serves BlueZ's pairing agent (`org.bluez.Agent1`), whose questions are asked and answered on the page.
- **Sound and Displays (D-128):** the Sound page lists PipeWire's outputs through `wpctl` (`termos_hw::sound`) and makes one the default (`[sound] device`); the Displays page edits `[[kms.display]]` and `[kms] displays` from sysfs's connectors (`termos_core::config_edit` keeps the file's comments). The desktop shows the volume in the status line on images, read at start and after each change, never on a timer.
- **Selected rows** draw their text in the theme's `fg` (`ThemeColors::selected`): every preset's text colours are tested against their backgrounds, AAA for high contrast and AA otherwise.
- **Session persistence (D-011, D-033):**
  - **Where:** snapshots go to `$XDG_STATE_HOME/termos/sessions/<server>/<session>.json`, with a versioned schema, mode 0600, written atomically.
  - **What:** the layout of every workspace and, per pane, the directory, the foreground program, and optionally (`save-scrollback`) the text. Command lines are kept only for allowlisted programs. Which pane is the drop-down terminal (D-120).
  - **When:** debounced after structural changes and at shutdown. They are deleted when a session ends on purpose.
  - **Restore:** a fresh server restores them by policy, `always | ask | never` (default ask). Shells restart in their directories and allowlisted programs (`restore-programs`) are re-run. Agent CLIs come back in their account and folder continuing their conversation (`SavedAgent`, `restore-agents`, D-116): an agent window as `termos agent external --resume [--conversation ID]`, an agent run in a shell typed into the restored shell with `tos`.
- **Shell integration (D-115, D-116):** bash, zsh, fish and PowerShell start with a built-in script (`termos_shell::integration`, written to `<data>/shell-integration/`) that loads the user's own configuration and then sets OSC 133 marks: `--rcfile` for bash, `ZDOTDIR` for zsh, `XDG_DATA_DIRS` (vendor configuration) for fish, `-NoExit -Command` for PowerShell. `[shell] integration = false` turns it off.
- **Logs:** `$XDG_STATE_HOME/termos/log/` (D-017).
- **On Windows** (D-038): config lives in `%APPDATA%\termos`, state (snapshots, logs) in `%LOCALAPPDATA%\termos`; the `XDG_*` variables still override both. The default shell is `pwsh`, then `powershell`, then `%COMSPEC%`. With no foreground process group there, the program a pane shows and saves is the newest one started under its shell; restored commands are quoted for PowerShell or cmd (D-106).

---

## 9. Apps and plugins (D-013)

- **Built-in apps** (`termos-apps`) implement an in-process trait defined in `termos-core` (agent windows and devkit panels implement it too):
  `App { title, icon, handle_key/handle_mouse/handle_paste -> effect, render(area, &mut ratatui::Buffer, theme), images, busy, covered, catch_up, set_waker, deadline, on_timer, reopen }`.
  - `icon` goes before the window's title; `covered` tells it that something lies over it, so that it takes no answers; `busy` turns it into a spinner, which moves only while some client animates (D-090); `catch_up` takes in finished background work before the title is drawn.
  - They run on the server loop and push heavy work to their own threads, asking for a redraw with `AppWaker` when it is done.
  - **Timers (D-052):** `deadline`/`on_timer` are scheduled only while the app is on screen for some client, so hidden apps cost nothing (D-028).
  - **Effects:** redraw, close, notify, run a command, `Copy(text)` (clipboard and history), `PasteAndClose(text)`.
  - **Widgets:** `termos_core::widgets` has a braille line chart, sparklines, meters (shaded along their length with `fill_at`) and an image slot; `termos_render::graphics::chart` draws a chart as a picture (D-090).
  - **Saved with the session (D-104):** `reopen` gives the palette command that opens the window again as it is (`files.open DIR`, `image.open PATH`, `monitor.open`...). Snapshots store it, and restore builds the app from it into the saved layout. Apps without one (agents, the harness, the tutorial) are left out.
- **The apps (D-049, D-052):**
  - image viewer (`image.open PATH`) and markdown viewer (`markdown.open PATH`, local pictures inline);
  - file manager (`files.open [DIR]`; `file.open PATH` opens by kind, `file.edit PATH` runs `$VISUAL`/`$EDITOR` in a new pane; deletes to the trash, D-050). Since M13c (D-122) a `Files` window of one or two panes with places and bookmarks; marks; archives browsed like folders, extracted and zipped (zip, tar, tar.gz, tar.zst); searches by name and text; a git column; bulk rename in the editor with undo; disk usage; open with (`file.open-system`);
  - system monitor (`monitor.open`, from `termos-hw`, sampling once a second only while visible); its process view (`processes.open [PID]`, D-122) lists every process (`termos_hw::procs`: user, time, state, command line, Linux ports), filtered, sorted or as a tree, and ends, kills, pauses and renices them, asking first;
  - clipboard manager (`clipboard.open`, prefix `=`): the server-wide history of copies, in memory only (D-050);
  - settings (`settings.open`): edits config.toml in place, keeping comments, and reloads;
  - About TermOS (`about.open`): version, system, file locations, licence (D-089).
  - the command center (`center.open`, prefix `C`; termos-center, opened through the launcher, §11, D-093).
- **Images (D-049):** apps report images with `App::images()` (a shared picture fitted into a cell rectangle, which may be scrolled partly above the app), shown through the ladder of §5.8.
- **Plain TUI programs** are first-class without any integration: they run in PTY windows, including the images they print (Kitty graphics, Sixel; D-048) and the Kitty keyboard protocol (D-046).
- **Out-of-process plugins (D-034):** a directory under `~/.config/termos/plugins/<name>/` with an executable and a `plugin.toml` (name, version, exec, `[permissions] windows/status/commands/notify`). Plugins run only while listed in `[plugins] enabled`.
  - **Launch:** the server launches them with its first session, passing `TERMOS_SOCKET`, `TERMOS_PLUGIN_NAME` and a per-launch `TERMOS_PLUGIN_TOKEN`.
  - **Connection:** the plugin connects to its own gate (§7) with `kind = plugin` and its token. The server opens the gate before the process and closes it when that ends.
  - **Environment:** variables named like a secret are taken out (`is_secret_env`), but for those the manifest names in `env`.
    - It can open, draw and close floating windows, set a status widget, register `<plugin>.<name>` commands (palette and control API), and post notifications, each only with the matching permission.
    - Keys, mouse, resizes and closes in its windows, and command invocations, come back as notifications.
  - **Windows:** plugin windows are in-process `App`s whose content the plugin draws remotely.
  - **Failure:** a plugin that exits or disconnects loses its UI and the user is notified. There's no automatic restart in v1.
  - **Sandbox (D-064):** on Linux and macOS (D-169), launched plugins run in the agent sandbox (§11) through `termos sandbox run`: only their own data folder (`TERMOS_PLUGIN_DATA`) writable, credentials, the runtime folder and listening sockets hidden, its gate kept reachable, the network only with the manifest's `network` permission. `[plugins] sandbox = false` turns it off. How well it holds is asked once, at the first plugin (`PluginSandbox::holds`): `plugin.list` says it, and the user is told where it is less than all.
  - **Languages:** `termos-plugin` is the Rust SDK; other languages speak JSON-RPC directly (the tests include a plain Python plugin).
- **The gallery (D-125, D-126):** a signed JSON index (`termos_apps::gallery`) of themes, layouts and WASM widgets. Every entry is signed with an Ed25519 key built into TermOS and every download matches its SHA-256 and kind before it is written where TermOS reads it (`themes/`, used by `[theme] name`; `layouts/`; `widgets/` plus a `[widgets.NAME]` table). `termos gallery` and the Gallery window (index and installs on threads). Native plugins and saved commands are not in it yet. docs/gallery.md.
- **Settings that move (D-126):** `termos settings export|import` (`termos_apps::settings_io`) archive the config, layouts, themes, the gallery's record and the AI accounts' names, never keys, histories, logs or snapshots, and scan what they collect with the redaction patterns. Import merges the config key by key with toml_edit and asks before replacing a file.
- **WASM widgets (D-051):** status-line widgets as components of the `termos:widget` WIT world (`crates/termos-plugin/wit/widget.wit`): `init(settings)`, `render(width) -> spans`, `tick`, `on-event(click)`; each call returns when the widget next wants to run, so a widget at rest is never called.
  - **Config:** `[widgets.<name>] path, settings, dirs, max-width`.
  - **Engine:** wasmtime (O-8, D-042), in every build (`wasm-widgets`, default on; D-050). One thread runs all widgets on a current-thread runtime, and only while some widget is configured.
  - **Sandbox:** WASI 0.2 without network, environment or files, except `dirs` read-only. Per call: fuel, 32 MiB of memory, 2 s, a bounded drawing. A widget that breaks a bound is stopped and reported.
  - **Sample:** `examples/widgets/pomodoro` (see [docs/widgets.md](docs/widgets.md)).

---

## 10. Developer environment (M5; D-004, D-012, D-053–D-056)

termos-devkit holds all of it; the CLI wires it in, and the desktop reaches it by running `termos` subcommands in panes, so termos-shell never depends on termos-devkit (§4).

- **mise (D-053):** the `mise` on `PATH` when it is 2025.10.0 or newer (or `TERMOS_MISE`), else a pinned release (2026.10.14) fetched with the system's `curl` into `<data>/mise/<version>/` and checked against SHA-256 sums compiled into TermOS. (TermOS links rustls since M6, for agents, D-058; mise is still fetched with `curl`.) Panes get mise's shims (and a fetched mise) at the front of `PATH`.
- **Toolchains (D-054):** `termos lang install|use|list|remove|check <lang>[@version]`. The runtime and its helpers become global defaults (`mise use --global`); language servers and debuggers are only installed (`mise install`), and editors start them through `mise exec` with their exact versions. Projects pin versions in `mise.toml` (or `.tool-versions`).
- **Registry (`langs`):** per language: the runtime, helpers, servers (mise spec, command, filetypes, root markers, whether a project root is required), the debugger (with port arguments for adapters that listen on a socket), Helix names, and platform limits naming the tool that has no build there (`termos lang install` leaves it out and says why).
- **Coverage** (each row checked on Linux x86_64 and aarch64 by the language CI):

  | Language | LSP | DAP |
  | --- | --- | --- |
  | Rust | rust-analyzer | codelldb |
  | C, C++ | clangd (none on aarch64 Linux) | codelldb |
  | Zig | zls | codelldb |
  | Go | gopls | delve |
  | Python | basedpyright + ruff | debugpy |
  | Java | jdtls (pinned milestone) | — |
  | Kotlin | kotlin-language-server | — |
  | C#/.NET | csharp-ls | netcoredbg |
  | JS/TS (Node, Bun) | vtsls | js-debug |
  | Deno | `deno lsp` | — |
  | HTML/CSS | vscode-html/css-language-server | — |
  | Lua | lua-language-server | — |
  | Shell | bash-language-server (+ shellcheck) | — |

  Servers come from mise backends: the registry, `npm:`, `pipx:` (through uv), `go:`, `dotnet:`, `github:` and `http:`.
- **Editors (D-012, D-054):** Neovim 0.12.6 under `NVIM_APPNAME=termos-nvim`: `init.lua` and `lua/termos/` are embedded and rewritten on setup, `lua/termos/generated.lua` lists the installed servers and debuggers with their commands, and `lua/user.lua` belongs to the user. Servers use Neovim's own `vim.lsp.config`/`enable`; nvim-dap, nvim-dap-ui and nvim-nio come through `vim.pack`, pinned to commits. Each part loads on its own. Helix gets a `languages.toml` (or `languages.termos.toml` beside the user's). `[dev] editor = auto | termos-nvim | helix | env` picks what `termos edit` and the file manager open.
- **Projects (D-055):** `termos create <template> [dir]`: embedded templates, one per language (Zig and .NET through their generators), with a `mise.toml` pinning the installed version, marked trusted for mise (D-056).
- **Tasks (D-055, D-134):** `termos_devkit::tasks`: `[tasks]` in a `termos.toml`, then the names in mise's settings, a justfile and a Makefile, then every script of `package.json` and `deno.json` (with the package manager its lock file names), then the language's defaults (Cargo, Go, Deno, Bun, Python with pytest and uv or poetry, CMake, .NET, Gradle, Maven, Zig, single-file Java and Kotlin, Lua, shell). The files are read by parsers of our own (fuzzed as `task_files`), never run. `termos task [NAME]`; the desktop's `task.build|run|test` and `task NAME` run it in a panel, where it marks its command as a block (OSC 133).
- **Running a project's command (D-134):** `termos_devkit::run`, one runner for a project's checks: a session (Unix) or job (Windows, `termos_devkit::job`) of its own, no terminal, no credentials, mise's tools on `PATH`, a bounded queue for its output, a time limit and a stopper. The output goes through `termos_core::runs`: plain text, masked by line (each stream by itself), 10 MiB at most, one file for each of the last 50 runs in `<state>/runs`. TermOS's agent logs its `run_command` there too, and `read_output` (agent and MCP server) reads or searches a run by its random id, 30 KB at a time.
- **Checks (D-140):** `termos_devkit::checks` says which tasks they are, reads the failed tests out of what the runners print (fuzzed as `check_failures`), compares a failure with one before a change (`judge`) and keeps results for exactly one state of the code (`<state>/checks`, a held file lock while they run). `termos_harness::checks` runs them, for `termos check`, best-of-N and the harness: in the agents' sandbox (§11) with a private network and a cache folder deleted afterwards; where there is none, only with the user's yes for the project (`trust::unsandboxed_checks`), else they count as not run. `exit 0` goes through the same command line first, so that a sandbox that does not start is no failed test. User guide: [docs/checks.md](docs/checks.md).
- **Snapshots and turns (D-140, D-141):** `termos_devkit::snapshots` writes a checkout's files as a git tree with a private index (`<state>/turns/<checkout>`) into an object folder of its own (`<git folder>/termos/objects`): no refs, no filters, no hooks, the user's index untouched, a deadline for every git call. `Shot::id` is the code a check's result is about; a `Glance` answers the same without leaving anything in the repository. `termos_devkit::turns` keeps an agent's turns between two of them. An undo plans, asks and writes file by file (`place`: relative to open folders, through no link, exchanged and looked at) after keeping what is there. The CLIs' hook (`termos agent event`) and TermOS's agent (`termos_core::turns::TurnHook`) say where a turn begins (`Moment::Begins`), goes on and ends; `agent.running` says whose agents still run. Beside the turns lie what could not be kept (`failed-*`), folders that took too long (`slow-*`) and the stamps for cleaning, which `termos undo --clean` does in a process of its own. The window is `turns_app`, the command `termos undo`. User guide: [docs/undo.md](docs/undo.md).
- **Programs found outside of projects (D-141):** `termos_core::programs` finds git, bubblewrap, socat and the forges' tools on the `PATH`, but not in a git checkout or below the present folder, where an agent may have put one.
- **Language servers for Claude Code (D-134):** `termos_devkit::claude_lsp` writes a plugin whose manifest starts the servers `editor::resolve` finds; `termos agent external claude` loads it with `--plugin-dir` when `[agents] claude-lsp` is on and the user allowed it for the project.
- **Git UI (O-3 → D-053):** `git.open` (prefix `g`) opens `termos git`, lazygit through mise, in a float.
- **Acceptance (D-056):** `termos lang check <lang>`: install, create the template, build, run (output checked) and test through `mise exec`, headless Neovim until every server for the main file has completed LSP `initialize`, then the debugger's DAP `initialize`. CI runs it per language and architecture (§17).
- **Dev rootfs (M5b, D-109, D-110):** `termos devroot create|enter|update|status|stop|remove`. Debian 13 from the official image's layer, pinned by digest per architecture (amd64, arm64), downloaded with `curl` from the repository the official image is built from and checked by size and SHA-256 before anything is unpacked into `<data>/devroot/rootfs` (on the images, the data partition). It is unpacked (the `tar` crate: owners, modes, setuid bits; no device nodes) and entered in a user namespace where the user is root and the user's subordinate IDs are 1–65 536 (util-linux 2.38's `unshare --map-users`, shadow's `newuidmap`), so apt and dpkg work and nothing runs as the host's root. Entering is bubblewrap in that namespace: the rootfs as `/`, its own `/dev`, `/proc` (a PID namespace), `/tmp` and `/run`, the host's `/sys`, DNS and hosts files read-only, the home (and a project folder outside it) read-write at their paths, the host's network, a clean environment. `update` is apt's upgrade. On hosts with Podman, `--podman` runs the same image by digest in the container `termos-devroot`, the only way off Linux. Hosted mode doesn't need a dev rootfs; it is there when wanted.
- **Packages (M5b, D-110):** `termos_devkit::packages` lists and searches four sources: mise (`mise ls --json`, its registry), the dev rootfs (dpkg's status file read directly, `apt-cache search` inside), the host's package manager (apt, dnf, pacman, zypper, apk, Homebrew, winget, Scoop: their own commands and output) and Podman (images, containers, `podman search`). The package manager app (`packages.open`) has a tab per source, lists and searches on threads, and lists again when the source's package database changes while it is drawn; installs, removals and upgrades are confirmed and then run as `termos pkg … --wait` in a window, where apt's questions and sudo's password are answered. `termos pkg list|search|install|remove|upgrade|setup|sources` is the same from any terminal.
- **Worktrees (M12a, D-113, D-114):** `termos_devkit::worktrees`, through the user's `git`. A worktree per task in `<root>/<repo>-<id>/<name>` on `termos/<name>`, recorded in a locked `registry.toml`, with a block of free ports (`PORT`, `TERMOS_PORT_<n>`) and a project's `[worktree]` setup, ignored files to copy and servers. Review data, commit, merge (in the base's checkout, or `git merge-tree` without one), archive, discard and restore (`refs/termos/archive/<name>`); pull requests through `gh` and `glab` (below). `termos worktree …`. The desktop opens a worktree as a workspace (`worktree.open`: agent, shell, servers; every pane in its folder gets its environment through the launcher's `worktree_env`). User guide: [docs/worktrees.md](docs/worktrees.md).
- **Reviews (M12a, M14c, D-114, D-139):** `termos_devkit::review_app`, the window for a worktree or any git folder (`checkout::Checkout`). `changes::look` lists what changed since the last commit or a branch, with `git status` and one `git diff` on a private copy of the index; `order` sorts and folds; `marks` keeps what was read (`<state>/reviews`). Comments leave as `AppEffect::TellAgent`; the desktop (`desktop/review.rs`) finds the agent that works in the checkout, or asks, and tells open reviews what the agents there said last (`App::agents_said`). `termos commit` commits in the user's own checkout after asking: everything is staged in a copy of the index, which replaces the real one under git's lock only while nothing else moved (`checkout::{Position, Staging}`). User guide: [docs/review.md](docs/review.md).
- **Pull requests (M14g, D-157):** `termos_devkit::forge` knows GitHub and GitLab: which repository a remote's address names (`Place`: also `*.ghe.com`, SSH on port 443, names from `~/.ssh/config`, and hosts `gh` or `glab` is signed in to), one pull request in it (`Pull`), and where one from a fork goes. It asks only through the user's `gh api` and `glab api` (`forge::tool`: in a process group of their own, from the state folder, without a prompt, two minutes at most), and decides by the answer, never by their exit status. `forge::github` puts state, checks and comments into one GraphQL question (`forge/query/`), `forge::gitlab` into a few REST requests; both give a `Look`, whose texts are masked, cleaned (`for_models`; a space after an `@` that a CLI would take for a mention of a file) and cut as they come in, so that what is kept, shown and sent is one text. `forge::logs` finds the failed step in a job's log. `follow::Following` decides without waiting or asking (the time is given) what is news and when to look again; the `Record` is in `<state>/follows`, with a held file lock while somebody follows. A commit in the checkout that the last answer does not know is waited for by the minute, and `termos pr status` asks anew then. `termos pr follow` is that somebody: a program in a pane that the user opens (`review.follow`, put aside at once) and that ends by itself, so nothing polls in the server. The review window reads the record with its usual look; what the user chooses there leaves as `AppEffect::TellAgent` with `paste`: into the prompt, and the Enter is the user's. User guide: [docs/pull-requests.md](docs/pull-requests.md).
- **Architecture limits:** `docs/languages.md`. On a Pi 3 or Zero 2 W (512 MB–1 GB RAM), jdtls, kotlin-language-server and Podman are impractical.

---

## 11. AI agent runtime (M6; D-058–D-064)

termos-ai holds all of it; the CLI hands the server a launcher for its windows (§4), and `termos secret|agent|audit|sandbox` reach it from the shell. User guide: [docs/agents.md](docs/agents.md).

- **The command center (M10c, D-092, D-093):** sessions record each turn's tokens and cost, each tool decision and their start and end in `termos_core::journal` (one private JSON-lines file per UTC day under `<state>/center/`, numbers and names only, `[center] keep-days`), and are in the list of agents (below) while they run. `termos-center` holds the window (Overview, AI, System, History), its data gathered on its own thread every 2 s while visible (termos-hw, the server's control API, audit chains, the log, the model cache and router, MCP servers, CLI agents) and the sampler thread that records CPU, memory and network every minute (`[center] sample`). User guide: [docs/center.md](docs/center.md).

- **The start page (M14f, D-153):** `start.open`, "AI: get started" (`termos_center::start`), the ways to an agent for who has none: an agent CLI, an API key, a model on this computer. The launcher opens it in place of an agent window when no configured provider could work (TermOS's router without a model, a company without a key and a name that is not there count as none, `local_provider::soon`), and an agent window that could not start leads there.
  - **One window comes in another's place** (`AppEffect::Instead`, `desktop/instead.rs`): the agent chosen there, with what was typed for it (`App::first_message`), in the same folder. When it cannot be opened, the old window stays. `agent.with PROVIDER [MODEL]` opens TermOS's agent with what was chosen; its launcher reads the config file anew, because the desktop may not have yet.
  - **For Codex on a local model** (§12, D-160) it opens at the models of this computer, and what is chosen there is for Codex. Where Codex is installed, `c` opens it on any of them.
  - **What it asks** of the computer and the network is the trait `Setup` (`start_data.rs`); `termos-cli/src/start_page.rs` answers. Each call runs on a thread of its own and has a number: an answer nobody waits for any more is dropped, and nothing is stored after a step back.
  - **A key** is a `SecretString` while it is typed, is tried by listing the models (where a service lists them for everybody, at an address only a key opens: `provider::check`), and stored only then. It goes only to the address the page names: a provider of the same kind at another address (a company's proxy) is another one, and is offered by its own name when its key is missing. The provider goes into `config.toml` with `config_edit`: one that is there already only gets its key; the default profile names the new one when it named none, or one that is not there, and there was one other at most.
  - **The Hub's models** are ranked by what fits with 32K of context and has tools, then by where it runs, then by downloads. **The download** (`downloads.rs`) belongs to the server: one at a time, on its own thread, it outlives the window and resumes. The unfinished file is locked (`Cache::pull`), so that `termos model pull` and the page never write into it together.
  User guide: [docs/ai-start.md](docs/ai-start.md).

- **Providers (D-058, D-059):**
  ```rust
  trait Provider {
      fn name(&self) -> &str;
      fn kind(&self) -> ProviderKind;
      fn list_models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>, ProviderError>>;
      fn window(&self, model: &str) -> Option<u32>; // tokens, as far as known; asks nobody
      fn clears(&self) -> Option<bool>; // leaves out old results of tools by itself; None: not known yet
      fn chat<'a>(&'a self, req: &'a ChatRequest, on_delta: &'a mut (dyn FnMut(Delta) + Send))
          -> BoxFuture<'a, Result<Reply, ProviderError>>; // deltas: text, thinking, tool start
  }
  ```
  - Our own thin clients over reqwest (rustls with ring) and one SSE parser (fuzzed: `sse_parse`): Anthropic's Messages API (version 2026-10-21, eager tool-input streaming, prompt caching, `thinking` blocks kept verbatim, `refusal` handled), OpenAI's Responses API at OpenAI's own address, and Chat Completions for Moonshot Kimi (its reasoning sent back with tool calls), any OpenAI-compatible server (Ollama, vLLM, LM Studio, OpenRouter) and the local router of §12 (`base-url` until M7).
  - **OpenAI's Responses API** (D-151; `provider::responses`, fuzzed as `responses_events`): OpenAI's current models take tools only there. `kind = "openai"` uses it at OpenAI's own address, and `api = "chat" | "responses"` in the provider's table says otherwise for any server like it. `store: false`, so each request has the whole conversation. The output items are kept raw (`Block::Opaque`, `openai-responses`), the encrypted reasoning too, and sent back unchanged and in order; the text and calls stand beside them, for other providers. Turns of other providers go as text and calls. Only `response.completed` ends an answer; the calls of one that was cut off are not run, and the model is told. A refused summary of the reasoning, or earlier reasoning the server cannot read (another account, model or server), is left out and the request sent once more. A server that has only the other of the two APIs leads to an error that says what to set.
  - **Model names are never hardcoded.** They're listed from the provider APIs (with context windows, output limits and, where listed, prices); when a provider can't list models, the user types one in. Profiles can store the chosen model.
  - **Errors say what they are** (`provider::errors`, fuzzed as `provider_errors`): the API's `code`, `type` or `error_type` first, then its words, the same for a refusal and for an error inside a stream. A conversation that is too long and an account without credit are kinds of their own and never sent again as they are; `Retry-After` is waited for, up to a minute. `for_user` says what to do. A provider takes its key out of every error before anybody else sees it. A turn that ends in an error is a failed one: the part of an answer that was there is no answer, in a window or for `agent::ask`.
  - **The model's window** comes from the config (`context`), a refusal, or the list of models, which a session asks for once in the background when the model was not picked from it. The window's status line shows how full it is.
- **Agent windows and the loop (D-059):** each window runs its session on its own thread with a single-threaded tokio runtime and shares a `View` with the window. Stream the reply → collect tool calls → ask the permission engine → confirm in the window if needed (diffs for file changes) → run (commands in the sandbox) → return the results → continue. Esc cancels; requests that failed before any output are retried (4 tries); 60 rounds of tool calls per message at most. Conversations only grow and are persisted in `$XDG_STATE_HOME/termos/agents/` (resume with `agent.resume`); tokens and cost are counted per session, cost only where prices are known (config or the provider's list). The saved file (`history::Saved`) also has the system prompt and a hash of the tools it was last sent with, and the model's window. What TermOS itself puts into a user message is a `Block::Context`: sent as text, shown by its name, never taken for the user's words (titles, lists).
- **A conversation longer than the window (D-143, D-152, D-158):** `termos_ai::room`. `Talk::messages` has all that was said and is what is saved; what is *sent* is made from it by `Talk::sent`, the same bytes each time.
  - **Length:** what the provider counted after the last answer, and a third of the bytes of what came since; more where its counts show that the results are denser (base64, numbers, some languages).
  - **A result's share** when it is made: a quarter of the window, half for all calls of a round, at least 2 KB. What is cut keeps its start (a command its end) and is kept whole as a run, for `read_output`.
  - **Before a request that would not fit** with room for the reply, the oldest results are left out down to half of the window: rarely and many at once, as each time costs the provider's cache. For less than an eighth of the window it is not done while an eighth is free for the reply. The places and the words in their place are saved (`Saved::shortened`) and do not change again. Never the user's words, rules, skills, or results the model has not read.
  - **Summaries (D-158, `room::summary`, `agent::summary`):** where leaving out every old result would not bring it to half of the window, the model's own notes take the place of its older turns. `Saved::summaries` is an overlay: `messages` stays whole, and `Talk::sent` begins with one user message made from it, then goes on with `messages[to..]`. `to` is an answer after a message of the user's side, between the rounds of a turn too, so all before it was a request that the provider has taken. The latest fifth of the window (20,000 tokens at most) stays as it is.
    - **Made by code, word for word:** the newest rules and changed instructions, each loaded skill, every text of the user with a number, and a record from the calls themselves: files written, commands with their exit status and run, calls of MCP servers' tools with their arguments and a line of the result (without room for all, the newest of each tool first), refusals. The tags of these parts are broken in all of them. Of others' words that TermOS put into a message, between fences after a line that says so (`for_models::DATA`), the beginning and the end stay.
    - **Made by the model:** notes under fixed headings, 500 to 2,500 words. The request is the conversation up to `to` with the same system prompt, tools and fields, and the task at its end: it is read from the cache, and roles stay roles. A model that calls a tool instead is asked once more with `tool_choice` none. What does not fit is summarised in up to four parts, each an ordinary summary.
    - **When:** the next request does not fit or takes 85% of the window, the summary frees an eighth of the window more than leaving out results, the conversation fits then, and a quarter of the window came since the last one; from 16,000 tokens on. Where Anthropic clears by itself, what it will clear is reckoned with (`anthropic::Clearing`, `Length::cleared`). Also after a refusal when nothing more can be left out. After a failure they are asked for again only where the conversation would end, and without them the part made by code goes alone.
    - **Taken** only when it is not cut off, calls nothing, has two of the headings (the task said again has none) and is at most five times as long as asked. Masked, marks of chat templates broken where the server reads them, and the tags of its place broken, so that nothing in it passes for the user's words. The permission engine never reads it.
    - **Shown** as `Item::Summary`, never as an answer (`agent::ask`, notifications). `[agents] summaries`: `auto`, `ask` (`Phase::Summarise`), `off`; without anybody there `ask` is `off`. The audit log has a note without the text.
  - **Anthropic** leaves results out itself (`context_management`, `clear_tool_uses_20250919`), as its models refuse thinking whose beginning has changed. With a summary all earlier thinking goes at once: it was about words that are gone. A server at another address gets the field until it refuses it; then TermOS shortens, and the thinking that no longer fits goes: `prefix_mismatch_behavior: "drop_block"` in the middle of a round, left out from the next turn on (`Saved::thinking_from`).
  - **After a refusal for length** two tries, with the limit the server named; where it names none, the length it refused counts as one. Results the model has not read yet are cut again where they are what does not fit. A message that was too long can be taken back (`Input::TakeBack`): the conversation is then as before it. A harness check round whose conversation is full begins a new one with the whole task (`Resume::instead`). A resumed conversation is sent with the system prompt it began with, what changed since at its end; with other tools its old thinking is left out. Calls that never got a result get one that says so.
- **The project's rules and skills (D-154):** text that somebody wrote for agents. What there is, is found in termos-core and has no trust of its own; whether it is used is the user's answer.
  - **Found** by `termos_core::rules`: from the repository's top (`project::repository`; outside of one there is nothing) down to the folder, in each the first of `AGENTS.md`, `CLAUDE.md`, `.claude/CLAUDE.md` with anything in it. A line `@path` is followed inside the repository, 4 deep, each file once. `termos_core::skills` finds `SKILL.md` folders below `.agents/skills` and reads their front matter with a small reader of its own (fuzzed as `skill_file`).
  - **Cleaned** by `termos_core::for_models`: no Markdown comments (but those in code, which a reader sees), no characters without a shape, and the marks of chat templates broken by a space, since llama-server and others read them in any text. The last two also in every result of a tool, with a note, for each server but those of who makes the model (`provider::reads_marks`). `for_models::Seen` is the way back: `write_file` and `edit_file` find the model's text in the file as the model saw it, and leave every other byte as it was.
  - **The answer:** `Launch::rules` is a `rules::Source`, asked on the session's own thread. In a window it is `termos_devkit::trust::Projects`, and `Phase::UseRules` asks when nobody has answered; `agent::ask` never asks, and who calls it (the CLI, the harness) settles it before. One answer for each repository, kept under a constant hash beside the others in `trust.json`; a trusted repository needs none. Windows that wait for the same answer go on with the first one.
  - **Where they go:** the rules with the first message, as a `Block::Context`, cut to an eighth of the window (32 KiB at most, 8 KiB when it is not known), the nearest files first. `Saved::rules` is the hash of what the model was told: when a conversation goes on and it differs, the new text goes with the next message and says that it replaces the old. Nothing sent before changes.
  - **The tool `skill`** (`termos_ai::tools::Skills`) has the names as an enum and the descriptions in its own, within 2% of the window and 8,000 bytes, made once for a conversation. Its result is the text and the folder, which is then in the policy's `read_paths`, also after a resume. It is never left out by shortening.
- **Tools:** `read_file`, `write_file` / `edit_file` (exact replacement, with a diff preview), `list_dir`; `search_code` (ripgrep's `grep` and `ignore` crates); `run_command`, PTY-backed so its output shows in the window as a terminal (the model gets plain text); `fetch_url` (redirects reported, not followed); MCP tools.
- **Permissions (D-060):** each profile has filesystem scopes (the workspace, `read-paths`, `write-paths`), command allow/deny patterns, a domain allowlist for `fetch_url`, an MCP server list, and ask/allow/deny per tool class. Destructive or network actions *always* ask: deleting files, discarding changes, force-pushing, installing packages, piping a download into a shell, running as another user, writing outside the workspace, touching credentials, and every command when the sandbox is missing or partial. "Allow for this session" is offered for the rest.
- **Sandbox (D-061):**
  - Commands run under bubblewrap: new mount/pid/ipc/uts/net namespaces, the system bound read-only, the workspace read-write, a private `/tmp`, credentials, sign-ins, the runtime folder and sockets others listen on hidden, no capabilities (`--cap-drop ALL`), and no network unless granted. A project's checks have a private one (`Network::Local`: loopback only, bubblewrap's to give).
  - Landlock adds defence in depth from inside, through `termos sandbox-exec` (writes, TCP, signal and abstract-socket scopes), which also drops credential-like environment variables. Landlock alone counts as partial (every command asks).
  - **System calls (D-167):** the same helper loads a seccomp filter last, just before it becomes the command (`sandbox::filter`, made by hand). It refuses what goes past files and networks: typing into a terminal, the kernel's keyring, io_uring, bpf, perf, modules, unusual kinds of sockets (vsock, AF_ALG, raw frames, SCTP, netlink but for routes), and for commands also namespaces and mounts. With `--scopes-only` those stay, as the CLI inside makes sandboxes with them. Every number above `filter::LAST` gets "not there": new calls are shut until somebody has looked at them, and the comment there says how. x86_64 (with i386) and aarch64; other processors' programs are ended. It is no condition for "full": a kernel without it runs commands as before, and `termos sandbox status` says so (asked with `--probe-calls`, since `--probe` keeps to one line). bubblewrap's own process 1 has no filter; Landlock keeps the program out of it. Where Landlock does not (before Linux 5.13, and before 6.12 around a CLI), the helper is process 1 itself (`--as-pid-1`, `sandbox/init.rs`).
  - **Around a whole agent CLI (D-159):** `sandbox::around::wrap_cli` is bubblewrap with Landlock's scopes and the wider filter only (`sandbox-exec --scopes-only`): with Landlock rules for files the kernel refuses every mount, and the CLI's own bubblewrap would not start. It takes `Bind`s (something else at a place, or read-only), never shows through one what is hidden, and is an error where bubblewrap is missing. Hidden folders and everything outside the writable ones hold; a read-only mount inside a writable folder does not, since the inner sandbox needs user namespaces. `nested_probe` tries both levels.
  - On Windows the helper runs the command in an AppContainer (D-108): the system readable as for every app, the workspace and `write-paths` writable, toolchains on `PATH` inside the profile readable, the rest of the profile out of reach, `internetClient` only with the network. Grants are recorded and kept (Windows rewrites every file's permissions to make one) until `termos sandbox reset`; the command runs suspended into a kill-on-close job, so it ends with the helper. Of a toolchain with something hidden in it only what is around that is granted, each thing by itself, and of the folder its names (`appcontainer::read_around`): a key that a program saves as a new file then has what its folder passes on, nothing. What was granted by itself is looked at before each command, as something new can be in its place.
  - **Plugins on Windows (D-170):** each has a container of its own (`termos_core::container`, `TermOS.Plugin.<hash of the state folder>.<name>`), with its folder to read, its data folder to write and the folder of the program that runs it (`sandbox::plugin`). The record is `<state>/plugins/<name>.grants`; one lock (`<state>/sandbox/lock`) is held for every change of an access list, since two changes at once lose an entry. The server knows the container's SID before the helper makes it, and opens the plugin's gate to that SID (`0x12019b`: reading and writing, not another instance of the pipe). The helper says on stderr what it opens and whether the container holds (`container::Said`); from then on the plugin speaks, and is not listened to. Where the container cannot be had, the plugin runs without one and the user is told. The server keeps each plugin in a job that ends with it. What plugins were given goes back when they are off the list.
  - **On macOS (D-169)** a command runs under Seatbelt: `/usr/bin/sandbox-exec -p RULES -D… -- termos sandbox-exec --tmp DIR -- COMMAND` (`sandbox::seatbelt`). The rules are a pure function of what the command may do, with a snapshot tested on every system: everything refused that is not named, reads allowed but for what is hidden, writes in the writable folders and a temporary one of the workspace's own, no Unix socket but those named (a gate, one in `write-paths`), no variables of other programs, no service that starts something outside. The later rule wins, so what must hold comes last, sorted by depth where hidden and writable folders are in each other; a folder that a rule depends on cannot be renamed or replaced. Paths go in as parameters, in the kernel's spelling (`/private/var`).
    - **The probe counts as whole only what it has seen refused:** `termos sandbox-exec --probe` starts itself under the rules, and a write outside, a hidden file, a connection and another program's variables must all fail, and ordinary work succeed, within 15 s. Else every command asks, and `Capabilities::refused` says why.
    - `Network::Local` is the Mac's own `localhost`. A sandbox cannot start inside another, so `wrap_cli` has none for macOS, and Claude Code and Codex windows keep to their own (`external::keeps_its_own`, `window_box::holds_itself`).
    - `.github/scripts/trial-hardening` asks a new macOS the questions the rules rest on.
- **Audit (D-062):** an append-only JSONL file per agent session in `$XDG_STATE_HOME/termos/audit/`. Entries are hash-chained (SHA-256 of the previous line; the conversation keeps the last hash) and record the tool, redacted arguments, the decision and why, a redacted result summary and timestamps. `termos audit verify` checks them; the viewer app (`audit.open`) lists them.
- **MCP (D-063):** an `rmcp` client over stdio and streamable HTTP. Each server must be listed by the profile; local servers launch inside the sandbox.
  - **Signing in (D-161):** `termos mcp login` is the one way; an agent's window opens it (Ctrl+L, `mcp.login NAME`). `termos_ai::mcp::oauth` lets rmcp do the protocol and does what rmcp leaves open: it refuses a service without PKCE, one that publishes nothing, addresses that are not https (or on this computer, where the server is there too), and a page that has nothing to do with the issuer unless the callback names it. `callback` waits on `localhost` (both addresses) for the answer with the right `state`, or takes it as pasted text.
  - **Tokens:** one secret `mcp.<server>` with the address, the endpoints, the client and the tokens (`tokens`; in pieces where Windows' keyring is too small), and `<state>/mcp/server-<name>.json` without anything secret, so that nobody is asked for a passphrase in vain. `signed` reads them anew for each request and renews them under a file lock, in a task that outlives the call: a renewal token can be good for one time only.
  - **When it ends:** a refused renewal marks it as ended for every window; where the service does not know TermOS any more, the registration goes with it. A server that does not take a token its service has just renewed gets no second renewal. A server at an address has 30 seconds until its tools are there.
  - **After a sign-in** the session connects again when its window gets the keys, or with the next message, if the mark is another one: no timer. The conversation stays; its tools are new.
  - **Questions (elicitation):** `questions::Handler` passes them to the session while a tool of that server runs, and `agent::servers` shows them one after the other (`Phase::Question`) beside the running call. They end with the call. The tools of a server that came with a sign-in count at once; where they leave no room for a conversation, the window names the server (`no_room_beside_tools`). What is typed is in the window only (`ui::question`), and goes to the server only. The server's words stand behind a bar, a long question is shown from its beginning, and no key answers what is not in the window.
- **External CLI agents (D-063):** Claude Code, Codex CLI, Gemini CLI, Antigravity CLI, aider and opencode have launcher presets (`agent.external NAME`) that open them in PTY windows, optionally under the sandbox. There an account's folder takes the place of the default one, which is hidden but for what the two share (`Account::shared`, read-only); with `sandbox.enabled` in Claude Code's settings the window uses `wrap_cli`, so that its own starts inside.
  - **In the sandbox (D-166):** the runtime folder and listening sockets are hidden, the window has a gate (§7), and `termos_cli::window_box` sees to the CLI's own folder. What runs or is followed later outside is read-only (`own_code`: Claude Code's `CODE`; hooks, rules, skills, plugins and instructions of Codex and Gemini CLI; the scripts that their settings name; what links among all these lead to, as nothing can be mounted on a link), and so are TermOS's own folders where the project holds them. What sessions outside have at work there is hidden (`own_code::at_work`: Claude Code's snapshots of the shell, Codex's link to the program that holds its commands; their sockets). A mount goes away when a program outside saves the file anew by renaming, and Codex and Gemini CLI write settings and answers into one file, so all of it is also compared: a record of hashes (`<state>/boxes/<pid>-<began>.json`) is made before the start, and the server looks when the gate closes (`Launcher::boxes_ended`), once no process has the gate mounted any more. Closing a pane kills `termos agent external`, so that one cannot. The next server looks at what a killed one left. Changes are named, nothing is put back. On macOS rules on paths take the place of the mounts, and nobody can tell whether something of the window still runs: the server looks at once.
  - **A socket that goes** between the listing and bubblewrap's mount would keep the window from starting: `window_box::run` makes a new line then. bubblewrap says itself whether the program had begun (`--json-status-fd`).
- **The list of agents (M14e, D-144):** `termos_core::agents` has a row for every agent the server knows: TermOS's own, the CLIs in panes, programs that report their status, Claude Code's background sessions, the harness's plan and running tasks.
  - Who runs them writes through a `Seat`, and dropping it removes its rows; who shows them reads, and is woken once per real change. Two writers' rows of one agent become one, by CLI, account and conversation, else by pane.
  - **Two sources for a pane (D-145):** its agent's hooks and what the program says of itself (OSC 7501). That it needs the user or failed: whichever says so. That a turn is over: the hooks, where they speak. Alone, the program counts, as over SSH. It is a claim: shown, never a reason to allow anything, and only a known agent in the middle of a turn holds back the sleep.
  - An open question has an id that is never used again, and an answer names it: what the user did not see is not answered. `Agents::answer` is only for a person's key or click in a window of TermOS (a test walks every control method and command). `Calm` keeps a key that was meant for something else from answering: half a second without any key.
- **Their hooks (M12b, D-116):** each account's settings run `termos agent event --cli NAME` (Claude Code's and Gemini CLI's `settings.json`, Codex's `hooks.json`, which Codex asks the user to trust) at a permission request or question, the end of a turn, a prompt, and a conversation's start and end. The command maps the hook's JSON to `agent.event` for its pane (`$TERMOS_PANE`) and does nothing outside TermOS; it always succeeds, and gives up on a server that does not answer within a second. It prints nothing, except for the answer of a permission request (below). Background sessions of Claude Code mark no pane, and an agent another agent starts does not take its place. Registered by `termos agent install`, `termos account add`, every agent window and `termos agent hooks` (`[agents.hooks] register`). User guide: [docs/attention.md](docs/attention.md).
- **Allow and Deny (D-147):** the hook of a permission request (`termos agent event --cli X waits`) sends the request whole through `agent.ask`, and the server keeps it while the question is in the list. An answer from the command center reaches exactly that hook, which prints it in the CLI's own format. In every other case it prints nothing, and the CLI asks itself.
  - **Beside or first:** Claude Code shows its prompt while the hook waits (570 s at most). Codex asks after the hook, so its hook waits only while nobody looks at the pane (60 s at most).
  - **It lets go** when the user types into the pane or goes there (Codex), the agent goes on by either source, the CLI or the hook ends, the setting is switched off, or the time is up.
  - **Never held:** what is cut or partly hidden by masking, an agent inside another's turn, plans and questions, browser tools; requests that the CLI's own rules or automatic reviewer decide.
  - **Written down first:** a chained audit log (`answers-<id>`) gets who asked what and the answer; without it nothing is allowed.
  - **Background sessions** of a Claude Code that TermOS installed come from `claude agents --json`, asked for when the window opens and with `r`, never on a timer (`termos_center::background`).
- **Claude Code and Codex CLI (M10d, D-094, D-095):**
  - **Installed by TermOS** (`termos_devkit::cli_agents`, `termos agent install|update|remove|status`): the vendors' native programs, fetched with the system's `curl` (HTTPS only) and checked before use. Claude Code: the `stable` channel's version, that release's `manifest.json`, the platform's SHA-256. Codex: the GitHub release's asset with the SHA-256 digest GitHub publishes (none: refused). They live in `<data>/agents/<name>/<version>/`, linked into `<data>/bin`, first on every pane's `PATH`. `agent.external claude|codex` runs TermOS's copy and offers to install when there is none; Claude Code's own updater is off for it (`DISABLE_AUTOUPDATER`).
  - **TermOS's MCP server** (`termos mcp serve`, `termos_ai::mcp_server`): MCP over stdio, written by hand (JSON-RPC lines; versions 2024-11-05 to 2026-07-28), reaching the server through the control API as the agent's own pane (`$TERMOS`, `$TERMOS_PANE`). Tools: `list_panes`, `read_pane` (the new `pane.read` method; keys masked), `send_to_pane` (never its own), `open_pane`, `run_in_pane`, `wait_for_pane`, `read_output`, `open_file`, `run_command`, `notify`, `copy_to_clipboard`. The CLI's own permission rules decide about each call, by the hints of the tools: those that can start a program or type into one are marked destructive and open-world. `[agents.termos-mcp]` denies tools and commands on top; every call goes to an audit log (`mcp-<id>`) and to the journal. Codex always asks before `run_in_pane`; Claude Code does with `[agents] ask-each-run`. Installing registers it (`claude mcp add --scope user`; `[mcp_servers.termos]` in Codex's `config.toml`, edited with toml_edit).
  - **Side by side, and in the background (D-146):** calls run as futures beside each other, at most 16 that wait, each on its own connection; taking one back ends only that one. `run_in_pane` runs a command in a pane that stays, keeps its output as a run (`read_output`), and answers when it has ended or after `wait_seconds`. The server also speaks 2026-07-28, which needs no opening handshake, beside the older versions, and there a call that takes over 5 s becomes a task the client asks after. Messages are 1 MB at most. TermOS's own client asks a server for 2026-07-28 first and opens it as before when that is refused.
  - **Their usage** (`termos_center::theirs`, `[center] cli-usage`): token counts, models and times from their session logs (`~/.claude/projects`, `~/.codex/sessions`), read incrementally into the command center's history; text fields are skipped by the deserializer.
  - **What the agents did each day** (`termos_center::days`, `days_app`, D-139): titles and folders from the CLIs' logs (`termos_devkit::talks`), TermOS's saved conversations and the harness's audit logs, read when the window opens and stored nowhere.
- **AI accounts (M11a, D-096, D-097):** several accounts per CLI, each a folder the CLI already supports (`CLAUDE_CONFIG_DIR`, `CODEX_HOME`) under `<data>/accounts/` (`termos_devkit::accounts`, `termos account`). `<data>/bin/claude` and `codex` are links to `termos`, which runs the real program as the pinned or active account (`crates/termos-cli/src/shim.rs`). Switching: the menu's Accounts, `account.use`, and "Continue as" on an agent window, which copies its folder's newest conversation into the other account and resumes it (`termos_devkit::conversations`). The shell reaches accounts through the launcher (`accounts()`, `use_account()`). The usage app (`termos_center::usage`, `usage.open`) shows each account's plan limits as the CLI reported them (Codex's logs; Claude Code's status line, recorded by `termos agent statusline`), its 5-hour window and week against the user's budgets, its tokens, and TermOS's own agents by provider. User guide: [docs/accounts.md](docs/accounts.md).
- **Sign-in, API keys, Gemini CLI (M11d, D-111, D-112):** `termos account sign-in` runs each CLI's own sign-in in the account's folder (`claude auth login`, `codex login` or `--device-auth` where no browser can open, Gemini CLI's Google login with `NO_BROWSER`); TermOS stores no subscription credential. `termos account status` asks the CLIs (`claude auth status`, `codex login status`; Gemini CLI's folder). An account may use an API key: Claude Code's and Gemini CLI's kept in the secret store (`account.<cli>.<name>`) and given by the shim as a `secrecy`-held variable (`termos_core::secret_env`), Codex's handed to `codex login --with-api-key`. The shims drop inherited sign-in variables for TermOS's accounts and keyed ones. Gemini CLI is the third CLI: its GitHub bundle (digest-checked, unpacked with the `zip` crate) run by mise's `node@22` through a launcher, accounts as `GEMINI_CLI_HOME` homes (`.gemini` inside, file logins), TermOS's server in its `settings.json`, usage from `tmp/*/chats/session-*.jsonl`, conversations carried through `projects.json`.
- **Antigravity CLI (M14g, D-155, D-156):** Google's `agy`, installed and opened, and driven by the user alone. `Tool::ALL` has it, `Tool::WITH_ACCOUNTS` (accounts, hooks, conversations, usage) does not; its name in TermOS is `antigravity`, its program `agy`.
  - **Installed** (`termos_devkit::antigravity`) from Google's bucket: `latest`, then that version's `manifest.json` with an address and a SHA-512 for each system. Where Linux has no glibc loader it is not offered. Before the first install the user is told what Google's terms mean for them, and only a yes installs (`crates/termos-cli/src/antigravity.rs`).
  - **One account, no hooks:** `termos account sign-in` and `status` run `agy login` and `agy login --status`; the MCP server goes in by `agy mcp add`; how it stands comes from OSC 7501. An `agy` that only opens Antigravity's editor is passed over.
  - **Nobody types for the user** (`crates/termos-shell/src/desktop/by_hand.rs`): `Desktop::is_refused` drops all that the control socket sends into its pane, with the reason. It is known by its window, by the programs in front (`PtyPane::programs_in_front`: also behind `tos agent external`, a script or the sandbox, and on Windows, where its own MCP server is the newest program), or by the name it gives itself (OSC 7501). A first message goes to the clipboard, and what the user sends from another window is pasted without the Enter. A restored window opens it without its conversation.
- **Skills and headless asks (M11b, D-098):** three skills (`termos`, `termos-dev`, `termos-agents`), built into the binary (`crates/termos-devkit/skills/`, `termos_devkit::skills`), are written into each Claude Code account's `skills` folder (one entry per real folder) and `~/.agents/skills` (Codex, Gemini CLI, Antigravity CLI, opencode), with a `.termos-skill` file of checksums: TermOS updates only its own unchanged copies and never touches a skill of the user's. `termos skills` installs, removes and reports; the server's start, `termos agent install` and `termos account add` keep them current (`[agents.skills] install`). `termos agent ask` runs one turn of TermOS's agent in the calling process (`termos_ai::agent::ask`): `Launch.headless` offers only the reading tools (and `skill`), turns every question into a refusal or an error, starts no MCP servers, and still audits, saves and records usage. `tos panes`, `tos read` and `tos run -p` give CLIs without TermOS's MCP server the same pane access. User guide: [docs/skills.md](docs/skills.md).
- **The harness (M11c, D-099, D-100):** `termos-harness`. A goal is planned by the planning route's backend (read-only; the answer's first JSON object, checked: `plan::parse`, fuzzed as `plan_parse`) into tasks of seven kinds, each with a tier (`[harness.routes]`, defaults from [docs/model-guide.md](docs/model-guide.md)). `route::route` tries the backends in `[harness] order` (Claude Code, Codex, then one API backend per provider: subscriptions first), each filling the tier with its model, passing over what cannot run, has spent the plan's API budget, or whose CLI reached its plan limit in the run (no backend of that CLI again: no account rotation, D-096); failures fall back to the next. `runner::Harness` runs on its own thread (a single-threaded runtime and a `LocalSet`): in a git repository (D-113, D-114) each editing task works in a worktree of its own made from the plan's branch, at once with the others (`parallel`), and is committed and merged into that branch when it finishes (a conflict reruns it on top once, a second stops the plan), the result reviewed in the plan's worktree; elsewhere edits run one at a time in the project after every earlier edit, read-only tasks alongside; dependencies' answers passed on; reviews first to another backend than their authors (`cross-review`). `backends`: `claude -p --output-format stream-json` (`acceptEdits` and `--allowedTools` for the project's build/test/lint tasks and `allow-commands`, or editing and shell tools disallowed), `codex exec --json` (`workspace-write` or `read-only` sandbox), both in their own process group (Windows: a job object, the CLI started suspended until it is in it, D-107) so a stop ends what they started, and TermOS's agent with `Headless::Edits` (workspace writes, allowed commands, everything else refused) or `ReadOnly`; their JSON lines are read by `events` (fuzzed as `cli_events`). Each hand-off goes into a hash-chained audit log (`harness-<plan>`, `audit::Event::Handoff`) and the journal (`journal::Event::Handoff`). The window (`harness.open [goal]`, `tos harness`) and `termos harness plan|run|status`. Best-of-N (`runner::best`, `termos harness best`, `harness.best`): one prompt to several backends, each attempt in a worktree, committed, the project's test task run on it, compared, one kept. User guide: [docs/harness.md](docs/harness.md).
  - **Checks and repairs (M14d, D-141):** `runner::setup` runs `[worktree] setup` once, before any task, and the other worktrees get a copy of what it made with its paths turned to theirs. `runner::checked` runs the project's checks on each task's commit before it is merged, compares what did not pass with the commit the task started from (`plan-<id>-before`, once for each tree), and sends it back into the same conversation up to `[harness] check-rounds` runs; then the task is merged and marked. A review's findings go back to the author once. All checks run on the plan's result at the end, in `plan-<id>-result`. `runner::asking` holds the run for the user's one answer where something would run without a sandbox (`RunView::question`).
  - **Claude Code's command sandbox:** `claude_sandbox` gives a run its own settings (writable folders, hosts, hidden sign-ins, no way out of it), says why it cannot be used, and takes away the empty files a killed one leaves. Variables that look like secrets are kept from the commands (`[harness] claude-env` lets some in).
  - **TermOS's sandbox around Claude Code (D-159, Linux):** `claude_box::make` gives each run, reading ones too, a command line of `wrap_cli`: the worktree and the account's folder writable, its settings, hooks, skills and plugins read-only (`CODE`), empty folders for what the account's other Claude Codes keep there while they work (`AT_WORK`: they run scripts from it, and one inside would clear away what it takes for leftovers), a copy of `.claude.json` for this run (`<runtime>/claude-box/<pid>-…`, a folder that the sandboxes of other agents hide), `claude_sandbox`'s inside. It is tried before each run with the real mounts. `run_cli` knows by the helper's line (`STARTED`) whether Claude Code began, and by `system/init` whether its session did: only before these it is run again, without the box. A stop goes to the program inside (`stop_box`), which gets three seconds. `Boxed::after` puts back a worktree's `.git` file, an account's links and its `.claude.json` when that is no file any more, and says what else changed. TermOS's MCP server and `$TERMOS` are out of reach for all its tasks, with the box or without.
- **Secrets (D-017, D-058):** stored with the `keyring` crate (Secret Service on Linux, Keychain on macOS, Credential Manager on Windows), or in an age file locked with a passphrase where no keyring service exists, as on bare metal. With `store = "auto"` a new key goes into the keyring where one answers, else into the file, and one is looked for in both, the keyring first (D-153). Every TermOS process keeps that file unlocked by itself: it looks before each use whether another has changed it, and writes under a lock (`secrets.lock`). They're handled as `secrecy` types, config refers to them as `keyring:<name>`, and they are redacted from everything TermOS writes.

---

## 12. Local models (M7, M14f, M14g; D-021, D-065–D-068, D-148, D-153, D-160)

- **CLI:** `termos model search|info|pull|list|rm|gc|recommend` and `termos models serve|status|stop|setup|sidecar` (docs/models.md). In a window: the start page (§11, D-153).
- **Downloads (D-066):** the Hub's JSON API (`HF_ENDPOINT` for another address), into `huggingface_hub`'s cache layout (`[models] cache`, `HF_HUB_CACHE`, `HF_HOME`), so other tools share the files. A pull pins a commit, resumes from `blobs/<id>.incomplete` with Range requests, and keeps a file only if its size and SHA-256 (LFS) or git blob SHA-1 match. The token is `[models] token` (`keyring:<name>`) or `HF_TOKEN`, sent only to the Hub. `gc` removes interrupted downloads, unreferenced blobs and, over the size limit, the least recently used snapshots.
- **Hardware detection** (`termos_hw::accel`, D-066):
  - CPU features (AVX2, AVX-512, VNNI, FMA, F16C; NEON, SVE, dotprod, i8mm), RAM;
  - NVIDIA through NVML (loaded dynamically), then `nvidia-smi`; AMD through sysfs, with ROCm when `/dev/kfd` exists;
  - the Vulkan loader; Metal on Apple Silicon;
  - the Pi model from the device tree;
  - Coral (USB IDs, `/dev/apex_*`), Hailo (`/dev/hailo*`) and Cloud TPU chips (Google PCI accelerators).
- **Fit estimation (D-066, D-148):**
  - **What a conversation keeps** (`termos_models::shape`), from the GGUF header, read with Range requests before a download: per layer full attention, a sliding window, a recurrent state, latent attention (no values), or nothing (shared layers, blocks for drafting), by llama.cpp's own rules for the architecture. Layers that run more than once keep it for each pass. An architecture it does not know is counted in full and marked so. The header's arrays are kept only up to one number per layer, all together at most 65,536.
  - **The sum:** weights (file sizes, less a table of more than 4 GiB that llama.cpp reads from the disk as needed, `--lazy-mode on`) + those caches + what llama-server may keep in system memory (earlier conversations and checkpoints, both limited by TermOS) + overhead (256 MiB + 5% of the weights + the attention mask). 10% of RAM stays free, and 1 GiB of a GPU, as llama.cpp leaves it: fully on the GPU, split, CPU, or too big. NVIDIA's cards, and equal ones, count together. RAM is what the process may use: the limit of its control group, less the files of loaded models, which Linux counts as free.
  - **The context:** `[models] context = "auto"` takes the most of 64K, 32K, 16K, 8K and 4K that fits, wholly on the GPU from 32K on, else with system memory, on the CPU alone 32K at most, never more than the model's own. A number is kept. Below 16K: "too short for agent work" (`termos_core::config::models::too_short`), in `termos model info`, the lists and the agent window. The router's `note` for a model says why and what to do, also of one without tools in its chat template; the agent window shows it.
  - It is shown before downloading; `pull` without a file takes one that leaves room for agent work, then the best placement, then the largest quantization. Files that belong to a model (projectors, draft models, importance matrices) are never taken for one.
- **Backends:**
  - **llama.cpp (D-065, O-6):** a `llama-server` subprocess per loaded GGUF model, on a localhost port with a per-start key passed in `LLAMA_API_KEY`. The binary is `[models] llama-server` or llama.cpp's official binaries for the machine from a pinned build (D-071; `[models] llama-cpp-version` overrides it), which mise puts into a folder of its own per build (`<data>/models/llama.cpp/`) when the first GGUF model starts; `[models] llama-cpp` picks the build (auto: Metal, Vulkan, CPU; CUDA and ROCm by hand, D-148). TermOS sets the context, one slot, and the limits of llama-server's own caches; llama.cpp places the layers, except on CPU builds (`--n-gpu-layers 0`). The right choice on a Raspberry Pi (CPU).
  - **candle (D-067, O-7):** BERT-family embedding models in-process, mean-pooled and normalized. No ONNX Runtime; chat stays with llama.cpp.
  - **Configured servers / the Python sidecar (D-068):** `[models.servers.<name>]` runs a command for the repositories it lists; `termos models sidecar vllm|transformers` sets up a uv venv and prints the entry. For high-end NVIDIA and AMD GPUs, and TPU VMs.
  - **Accelerators, with honest limits** (docs/models.md):
    - Cloud TPU works only on a TPU VM, through vLLM's TPU support in the sidecar.
    - Coral Edge TPU runs only small int8 TFLite models compiled for it, such as vision and audio classifiers. It can't run LLMs.
    - Hailo runs compiled HEF models (mostly vision) through Hailo's own runtime. TermOS runs no LLMs on it.
- **Router (D-068):** `termos models serve`, hyper on 127.0.0.1 (and optionally a Unix socket), token-protected: `/v1/models` (chat models, with `context_length`; `?all=true` the rest), `/v1/chat/completions` and its `/input_tokens`, `/v1/completions`, `/v1/embeddings` (streamed through), `/v1/responses` (translated, below), `/health`, `/admin/stop`. Model ids are the repository, or `repo:quant` / `repo:path` when it holds several. Backends start on their first request; over the memory budget (default 90% of RAM + VRAM), the least recently used are stopped and waited for, each once its answers are done.
- **Starts (D-148):** free memory is read before each, and for `/v1/models`, which says what a model would get now. One that got less than 16K starts again when clearly more is free than at its last start. One whose process ended, or whose files were removed, does not stay. A start that fails for memory is tried with the next smaller context, down to 8K; what would fail again answers 422, which clients do not repeat. A start belongs to the router, not to the request: it goes on when the client is gone, and later requests join it. A stream that is silent for 5 s (loading, a long prompt: llama-server sends no headers before it has read it) is answered with comment lines every 15 s, and errors then come as events.
- **The endpoint:** the router writes `<runtime>/models.json` (0600) with its URL and token; agents' `local` provider without `base-url` reads it, starting `termos models serve --daemon` when no router answers. termos-ai reads the file through termos-core and never links termos-models. When the cache has a chat model and no local provider is configured, the `termos` binary adds one named `local` to the settings that agent windows and `termos agent ask` get (`local_provider.rs`), and to nothing else: the harness's routes stay as configured.
- **Codex CLI on such a model (D-160):** `termos agent external codex --local [MODEL]`, `agent.codex-local`.
  - **The translation** (`termos_models::responses`, pure, fuzzed as `codex_responses`; `router/responses.rs` says when the client hears what) is for llama-server's Responses API as of the pinned build. To it: the texts before the conversation become `instructions`, later ones a marked message of the user, as do outputs of tools that nobody called (a plan the user agreed to), neighbouring messages of the user one; `namespace` tools become plain functions; hosted tools and items that say nothing to a model are left out and logged by kind; an unknown item is refused by name, as llama-server would then refuse the conversation for good; the arguments of a broken earlier call are wrapped, as chat templates want an object. Codex's request for a title is refused. Back: names; `response.in_progress` after 5 s and then every 15 s without an event, also after the headers; `response.failed` with codes Codex knows, HTTP 400 `invalid_prompt` for what would fail again. Finished items wait for the event after them: an answer that ran out of context is `context_length_exceeded`, and nobody runs half a command. Only a summary of the conversation that fills the context by itself is `invalid_prompt`: Codex would leave out one message and begin again, as often as there are messages. Everything else passes as it came.
  - **The relay** (`termos_models::relay`): Codex keeps the address and key it began with, and the router has new ones at each start. So `termos agent external`, which stays Codex's parent, answers `POST /v1/responses` at an address of the window's own, and finds or starts the router for each question. The router's token stays out of Codex's environment.
  - **The folder** (`termos_devkit::codex_local`): `<data>/accounts/codex-local/home` is `CODEX_HOME`, made once, with settings that keep the first request small. It is in no list of accounts, so nothing about accounts applies; `talks::homes` adds it for the days. The arguments of a preset of the user's (`[agents.external.codex]`) stay out as well. Address, model and a catalog (context, a short base prompt, compacting at 75 %) are options of each start.
  - **The model travels as the account's name**, `local:org/model` (`termos_core::agents::local_model`): in `agent.external codex@…`, a window's title, snapshots and what the hooks report. `local:` alone asks `Launcher::local_models`; unless there is exactly one, the start page opens at its models (`LaunchKind::Start` with `local`).

---

## 13. Bare-metal image (M8–M9, M13d–M13e; D-072, D-074–D-080, D-124, D-128)

- **Build (D-074):** Buildroot 2026.02.1 (pinned, checksum-checked) with the `BR2_EXTERNAL` tree in `crates/termos-image/br2-external/`. Each target is one of Buildroot's board defconfigs plus TermOS fragments (the Bootlin glibc toolchain, D-014; packages; overlay; layout); every fragment setting is checked after `olddefconfig`. `termos` (with `kms`) is built by cargo with the pinned Rust, linked by Buildroot's GCC against the image's sysroot, and installed by a small package. `cargo xtask image list|build|boot`.
- **Targets:**
  - x86_64: one disk image for BIOS and UEFI (GRUB2);
  - generic aarch64 UEFI and QEMU `virt` (GRUB2, D-072);
  - Raspberry Pi 5 and 4;
  - Raspberry Pi 3 and Zero 2 W, best effort (all aarch64).
- **Boot flow (D-075):**
  1. firmware → GRUB2 (a Pi: its firmware) → the kernel on the boot partition (KMS drivers: virtio-gpu, simpledrm, bochs, vc4/v3d; i915 and amdgpu as the board configs have them);
  2. BusyBox init (D-072);
  3. mounts: the read-only squashfs root in the chosen slot, the data partition on `/data` (`/home`, iwd's networks, D-Bus's machine ID and dhcpcd's leases bound from it; `/etc/shadow` and `/etc/localtime` link into `/data/etc`, D-124), a tmpfs on `/media` for USB drives;
  4. eudev, D-Bus, BusyBox ntpd (`[clock] ntp-servers`), iwd, dhcpcd, BlueZ's bluetoothd (pairings on the data partition, D-128), seatd;
  5. on tty1 as the user `termos`, respawned if it stops: a session bus and PipeWire, which starts WirePlumber (D-128), then `termos --kms`;
  6. first-run setup (the tutorial);
  7. once the console's first frame is up, the booted slot is marked good (D-078).
- **Partitions (D-124):** GPT on x86_64 (with a BIOS boot partition for GRUB's core image) and aarch64-virt, MBR on Pis (and on disks installed before M13d): boot, rootfs A, rootfs B, data (label `termos-data`). GRUB passes the `PARTUUID` of the slot on its own disk (`probe --part-uuid`); boot scripts find that disk's other partitions by GPT name or MBR number, and RAUC's configuration is written from them at boot. `termos install` gives an installed GPT disk new ids. The data partition holds home, Wi-Fi networks, the dev rootfs (under the home), and later models and containers. Updates (M9) are atomic A/B with RAUC (D-078): signed bundles, the kernel inside each slot, and boot-loader fallback (GRUB's environment; the Pi's tryboot).
- **Updates (D-078):** `termos update` checks GitHub Releases only when asked, downloads a RAUC bundle (verity, signed, `compatible=termos-<target>`) and has `termos system` (root, through one sudo rule) install it into the other slot. GRUB runs RAUC's slot-selection script over a `grubenv` on the boot partition and loads the kernel from the chosen slot's squashfs; a Pi uses RAUC's custom backend over the firmware's tryboot, with each slot's boot files under `slot-a/` and `slot-b/`. A slot that is not marked good within five minutes, or panics, is tried once and then left for the other.
- **Install (D-080):** the x86_64 live ISO (xorriso after the disk image; GRUB for BIOS, USB and UEFI) runs the root file system as an initramfs (`termos.live`: no disk touched) and carries the disk image, which `termos install` writes to a whole disk. Any image grows its data partition to the end of its disk on first boot.
- **The machine (D-124):** a lock screen in the console (§5.9); a Power menu (lock, suspend, restart, shut down); the battery in the status line (`termos_hw::power`) with low-battery steps; brightness through the backlight's sysfs file (group `video`, a udev rule); tzdata with `termos system set-time-zone`; USB drives from udev's netlink events and sysfs (`termos_hw::drives`), mounted by `termos system mount` on `/media/LABEL`; amdgpu as a module with its firmware on x86_64.
- **Displays, sound and Bluetooth (D-128):** every connected display (§5.9); PipeWire with WirePlumber on ALSA (HD Audio, USB, virtio and HDMI audio); BlueZ with its audio, HID and HoG plugins, so keyboards, mice and headsets pair; Intel, Realtek and MediaTek Bluetooth firmware on PCs and the Broadcom chip's on Pis, their drivers as modules.
- **QEMU boot tests (D-076):** x86_64 (OVMF and SeaBIOS) and aarch64 virt (AAVMF) with virtio-gpu (two heads, of which QEMU lights only the first without a window) and an HD Audio card with no host audio (D-128).
  - TermOS prints `TERMOS-READY` on the serial console after its first frame.
  - The harness takes a QMP `screendump` and checks the desktop's structure: not blank, and the status bar row present.
  - Idle RAM is reported by the image after it settles, asked for through `fw_cfg`, and must stay under 150 MB (D-019).
  - The console reports its displays; the desktop's user sets the volume and mutes through PipeWire and must read them back; BlueZ must answer that user (D-128).
  - The disk is a qcow2 overlay 1 GiB bigger than the image, so the data partition's growth is checked too. `--update` installs a newer bundle over HTTP and starts it, then a broken one and sees the fallback; `--install` installs from the ISO onto an empty disk, which then starts alone with each firmware.

---

## 14. Security model

- **Socket:** one server per user, with an owner-checked 0700 socket directory, a 0600 socket and peer-uid checks. On Windows: a named pipe with an owner-only protected DACL, remote clients rejected, the first instance reserved, SID checks in both directions, and anonymous impersonation level for clients (D-036).
- **Plugins:** they run only when enabled in the config. Each identifies itself with a per-launch token (128 bits from the OS generator, D-040) at an endpoint of its own (§7) and gets only the permissions its manifest asks for (D-034). Where the sandbox is less than whole (Landlock alone, a Mac where the probe fails, a program that no AppContainer can start) a plugin can still reach the session's socket; the user is told, and `plugin.list` says it everywhere.
- **The way out through TermOS (D-166):** a sandbox that can reach the session's socket holds nothing. It is hidden in every one, by its path and with the runtime folder; what is let in is a gate. Abstract sockets are held by Landlock's scopes from Linux 6.12.
- **WASM widgets (D-051):** WASI without network or environment; files only where `dirs` grants, read-only; fuel, memory, time and output bounds on every call.
- **Clipboard history (D-050):** in the server's memory only; never in logs, `Debug` output or snapshots.
- **File manager:** deleting moves to the system trash; a permanent delete needs a second confirmation. Previews never run anything; pictures in markdown are read only from local files.
- **No plaintext secrets** anywhere: config, logs, snapshots, conversations or audit records. API keys live in the OS keyring or an age-encrypted file (D-058). One typed on the start page is shown as dots, and stored only once its service took it (D-153).
  - Scrollback persistence is opt-in.
  - Snapshots keep command lines only for allowlisted programs.
  - Plugin tokens are never logged.
- **Agents and plugins (D-060–D-064):** least privilege (profiles), the bubblewrap + Landlock + seccomp sandbox (Seatbelt on macOS) for agents' commands, local MCP servers and launched plugins, confirmation for destructive or network actions, a tamper-evident audit log, and redaction of keys and credential-shaped text from everything written down. A canary-key test runs a whole session on the real desktop and checks logs, audit records, conversations and snapshots.
- **Repositories (D-131):** a repository's own hooks, MCP servers, setup commands and `[tasks]` run only after one question, whose answer is kept for a hash of each, and so do its layouts and saved commands when the user opens one (D-135); `termos_core::project` says which `termos.toml` count and reads them, for the question and for everyone else, so what it could not show is not run (D-136). The harness checks the folder of each attempt just before it starts, and runs it without them otherwise.
  - Its rules and skills are text, and an answer of their own (D-154): they can give bad advice, so they need a yes, but no new one for each edit. They allow nothing: the permission engine and the sandbox decide as without them. Cleaning takes away the ways to hide advice or to forge who gives it, and is no defence against the advice itself.
  - The agents' sandbox keeps `.git` read-only, and TermOS's git calls in folders agents write name the git folder themselves, use no hooks or `core.fsmonitor`, and never look into repositories inside.
  - A repository nobody vouched for is only looked at (Files' git column, reviews): `termos_core::git::look` leaves out its filters, hooks and file monitor, writes and fetches nothing, and ends after two minutes (D-135, D-139).
  - What an archive brings stays in the folder it is extracted into, replaces nothing, and does not reach a `.git` there.
  - Lines an agent adds are searched for credentials before TermOS commits, merges or pushes them.
- **Listeners:** nothing listens on the network by default. The model router (D-068) binds 127.0.0.1 or a 0600 Unix socket and needs a per-start token, which only the 0600 endpoint file in the runtime folder holds (hidden from agents' commands). Each llama-server gets its own key through its environment, not its command line, and is stopped if it does not check it.
- **Supply chain:** cargo-deny checks licenses, advisories and sources (crates.io only, plus patched copies of crates in `third_party/`, each listed with its change in its README, D-070); `Cargo.lock` is committed; Actions are pinned to major versions (SHA pinning to be reconsidered in M9).
- **Agent CLIs (D-094, D-095):** Claude Code and Codex CLI are downloaded over HTTPS only and checked against the SHA-256 their vendors publish (Claude Code's release manifest, GitHub's asset digest) before anything is kept; a mismatch installs nothing, and a release without a digest is refused. TermOS's MCP server acts only as the agent's pane, never types into that pane, is limited by `[agents.termos-mcp]`, masks keys in pane text it returns, and audits every call (where it cannot, as in the sandbox, its tools only read, D-137). Reading their usage logs keeps numbers only; the daily list shows titles, masked, and keeps nothing (D-139). TermOS's skills (D-098) are text built into the binary, written only into folders the CLIs read and only over TermOS's own unchanged copies; `tos read` masks keys as `read_pane` does. `termos agent ask` cannot write, run commands, fetch or reach MCP servers, refuses anything that would need approval, and is audited like a window. The harness's headless CLIs edit only within the project and run only the project's build, test and lint tasks and `[harness] allow-commands` (Claude Code's permission rules; Codex's own workspace-write sandbox, without network), refusals reported; TermOS's agent under it never asks and refuses what it would ask; every hand-off is audited.
- **Dev rootfs (D-110):** its image is downloaded over HTTPS and checked by size and SHA-256 against values compiled in before anything is unpacked; inside, root is the user's own user namespace (the user and the user's subordinate IDs), never the host's root, with the home and the project folder as the only host folders writable. `termos pkg` passes a package name as one argument, never an option or shell text, and runs the host's package manager through `sudo` only in a window where the user types the password.
- **Answers to agents (D-144, D-147):** only a person's key or click allows what an agent asks. No control method, command, plugin or MCP tool answers a question, and the socket cannot type into a pane whose agent asks. This is a rule, not a wall: a program that runs as the user outside a sandbox can attach as a client, or type into a pane where one is attached, and do what the user can.
  - Allow is only there when every line of the request is on the screen, uncovered and unmasked where a mask could hide shell code; the agent's words stand behind a bar, so that they do not look like TermOS's.
  - A key that was meant for a pane the focus just left, a key with Ctrl or Alt, the click that brings the user to a window, and what comes from a terminal that shows only a part of the session answer nothing.
  - What a program says of itself opens no question to the socket: where nobody was seen to answer, only the agent's hooks do.
- **MCP servers (D-161):** what a server says of itself is a claim: it is shown by its name in the config, its pages with their host, in ASCII. Pages open only by the user's key or command, and only over https. A token goes to the address it was given for, and is masked in results that repeat it. rmcp's log lines have codes and tokens in them, and in its errors what a server answered; they are dropped whatever `TERMOS_LOG` says (`termos_core::log::may_be_logged`). A sign-in allows no tool. Agents cannot start one with TermOS's `run_command`; whoever may run programs in a window can type `termos mcp login` there. While that waits, as at every question a `termos` command asks (`pane::Waits`, OSC 7501 `blocked` under an id of its own), nothing from the control socket gets there, for as long as the command's process group has the terminal; and what was typed before the desktop knew of the question is thrown away. `state` and `code` in the address of a sign-in are masked in what agents read: an agent could else end the sign-in with somebody else's account. Nothing but the window answers a server's question.
- **Pull requests (D-157):** comments, names and logs are other people's words. They are shown with who wrote them and whether that person may write to the repository, go to an agent only when the user chose them, between fences and called data, and are never sent by TermOS itself. Which pull request it is comes from TermOS's own record or from the forge by the branch, never from an agent. `gh` and `glab` keep their tokens; a server that is not github.com, `*.ghe.com` or gitlab.com is asked only where they are signed in, or where `GITLAB_HOST` names it. Agents cannot start a follower, or `worktree.at` and `worktree.run`, with TermOS's `run_command` (in a shell they can type `termos pr follow`, which only asks and tells); the question before a pull request goes to another repository is the user's alone.
- **What programs say of themselves (D-145)** is a claim. Its texts are masked and shortened, appear only in TermOS's own windows and toasts, and go neither to `pane.list` nor to the terminal around TermOS. The name shown there is that of a known agent, the program's `app` or the process, never a title.
- **Commands in panes for agents (D-146):** `run_in_pane` runs outside the CLI's sandbox, as `open_pane` does, so it is marked destructive, asked for and audited. What `wait_for_pane` returns is masked as it is searched; denying `read_pane` denies it too.
- **Developer tools (D-053, D-056):** besides the agent CLIs above and the dev rootfs, the only download TermOS makes itself is mise, over HTTPS only (`curl --proto =https --tlsv1.2`), checked against SHA-256 sums compiled in before it is used. Everything else is mise's to download and verify. The `mise.toml` files TermOS writes list only tools and are marked trusted; TermOS never trusts a project's own mise config for you. Neovim plugins are pinned to commits.
- **The gallery (D-126):** nothing is installed unless every entry of the index verifies with a built-in Ed25519 key and the download matches its signed SHA-256 and its kind; only themes (data), layouts (whose commands run when opened, and are shown on installing) and sandboxed WASM widgets at first, never granted folders. Settings exports never collect keys, the secrets file, histories, logs or snapshots, and refuse to write a line shaped like a key.
- **Bare metal:** a read-only root with signed A/B updates (bundles must chain to the image's keyring, checked for the code-signing purpose). The desktop's user reaches root only through `termos system`, which one sudo rule allows and which does a fixed set of things with checked arguments: install a bundle or the disk image, restart, power off, the Pi's boot-loader backend, save or forget a Wi-Fi network (D-078, D-081); set and check the user's password, lock VT switching, suspend, set the time zone, mount and unmount USB drives under `/media` (never set-user-id or devices), and list the NTP servers (D-124). These refuse to run outside a TermOS image. The live system touches no disk until `termos install` is told which.
- **The lock screen (D-123, D-124):** the system user's password, sha512crypt in `/etc/shadow` (on the data partition), checked only by root's verb, which waits after a wrong one; the console waits longer after three. It guards the keyboard and screen, not running programs or attached clients; the boot menu's "without the lock" entry is the way back in (as with any disk that is not encrypted).

---

## 15. Performance budgets (definitions: D-019)

| Budget | Target | How it's measured | Enforced from |
| --- | --- | --- | --- |
| Idle CPU | < 1% of one core | CPU time of server + client over 60 s with an idle shell window; automated test | M1 |
| Input→frame latency | < 16 ms x86_64, < 33 ms Pi 4 (p99) | Timestamps from reading input to flushing the frame, plus an end-to-end PTY harness | M1 (x86), M8/M9 (Pi) |
| Base desktop RAM | < 150 MB | Hosted: RSS of server + client. Bare metal: MemTotal − MemAvailable in QEMU | M1 (hosted), M8 (bare metal) |
| Throughput | No regressions | criterion benchmarks for compose, diff and encode; `cat` of a large file | M1 |

---

## 16. Testing strategy

- **Unit tests** in each crate, next to the code.
- **Apps** are snapshot-tested through a fixture source where the real one would vary (the system monitor) and against temporary folders and files (the file manager, settings).
- **WASM widgets** are tested with the sample's build kept in `crates/termos-shell/tests/fixtures/`; CI rebuilds it from source and runs the same tests against the fresh build.
- **Snapshot tests** (`insta`): a `Grid` renders to text plus a style layer. The headless client drives the full desktop: inject input, then snapshot the screen. These cover chrome, layouts, apps and overlays.
- **Integration tests:** real PTYs (`sh -c …`), client/server over the socket (sessions, detach, snapshots and restore, plugins), the real daemon driven through its CLI, config hot reload, and recorded provider fixtures with mock servers. CI never uses live API keys.
- **Agents (M6):** provider contract tests run the real HTTP clients against a mock server answering with fixtures in the documented formats (streams cut at arbitrary bytes); a whole session runs against a scripted provider (passphrase, model list, approvals, a PTY command, the audit chain, the history); the permission engine, classifier, redactor and audit chain have unit tests; through the real binary, the sandbox must refuse writes outside the workspace and the network, the test program tries the refused system calls from inside it (a small interpreter runs the filter for the other processors), a sandboxed plugin must reach its gate and not the session's socket, a sandboxed agent window none of the control methods but those of its gate (all are tried from inside) and no program of the desktop, a tampered log must fail `termos audit verify`, and the canary key must be nowhere after a session on the desktop. No live keys anywhere.
- **Local models (M7):** downloads against a mock Hub (an interrupted transfer resumes, a checksum mismatch is rejected, gated repositories ask for a token, the cache layout and GC); the estimator against known model shapes; GGUF headers built in tests; the router end to end with a stand-in llama-server (a Python script), a configured server and a tiny random BERT for candle (on-demand starts, the token, eviction within the budget, streaming; the context for the free memory, starts that fail for memory, comments while a model loads, loading that outlives its request); the agents' router discovery against a stand-in `termos`. The CI `models` job does it for real (§17).
- **Developer environment:** `termos lang`, `edit`, `create`, `task` and `lang check` are tested against a stand-in mise script (`TERMOS_MISE`) that logs its arguments and runs what follows `exec --`; DAP framing against in-memory and socket adapters. Real installs, builds, LSP and DAP handshakes run in the language CI (§17).
- **Property tests** (`proptest`) for layout invariants (no overlaps or gaps, sizes sum to the parent), rectangle subtraction and the block raster.
- **Golden bytes** for the Kitty, Sixel and iTerm2 encoders and the Kitty keyboard protocol table, and a Sixel round trip.
- **Fuzzing** with `cargo-fuzz` (on a nightly toolchain, separate from the pinned one):
  - VT input (M1), and terminal input decoding (`input_decode`: the same events however the bytes are split);
  - config parsing (M2);
  - protocol decoding (`proto_decode`: frames and JSON-RPC);
  - capability replies (`caps_reply`), Sixel decoding (`sixel_decode`), the image interceptor (`apc_dcs_intercept`) and notifications and shell marks (`osc_signals`), and programs' status (`program_status`);
  - link and path detection (`link_detect`), layout files (`layout_parse`) and SSH configs (`ssh_config`);
  - udev events (`uevent_parse`), the gallery's index (`gallery_index`) and `wpctl`'s output (`wpctl_parse`);
  - command lines (`command_line`), a repository's own files (`repo_text`), skills and what is taken out of text for models (`skill_file`), git's lists of changes (`git_changes`), task files and run outputs (`task_files`), what tests and linters print (`check_failures`), what GitHub and GitLab answer, their jobs' logs and addresses (`forge_replies`), records of turns and git's trees (`snapshots`), plans (`plan_parse`), the agent CLIs' events (`cli_events`) and logs (`talks`), MCP messages (`mcp_message`), and what comes back from a sign-in and the forms of MCP servers (`oauth_replies`);
  - markdown layout (`markdown_layout`);
  - provider event streams (`sse_parse`), replies of OpenAI's Responses API and what is sent back of them (`responses_events`), the same API between Codex CLI and a local model (`codex_responses`), and what providers say went wrong (`provider_errors`);
  - GGUF headers (`gguf_parse`), with the fit estimate over whatever they claim;
  - QEMU screenshots for the boot tests (`ppm_parse`).
  
  CI runs a timed smoke pass on every push and longer scheduled runs.
- **The KMS console (M8):** the rasterizer against the bundled font (metrics, glyphs, bold and italic, missing glyphs, box drawing joining across cells, attributes, the cursor, clipping, wide characters), a sample screen to look at (`TERMOS_RASTER_PNG`); the console's screen state (damage, the cursor, resizes), keys through real XKB keymaps (US, German), the mouse. A criterion benchmark for full and one-row repaints.
- **QEMU boot tests** (M8, D-076): `cargo xtask image boot`; the harness's own parts (PPM and screenshot checks, PNG, serial markers, QMP against a fake QEMU, fragment checks) have unit tests.
- **Gates:** fmt, clippy `-D warnings` on every platform, cargo-deny, and `xtask check-todos` (work markers, SPDX headers, and that workflows name every action by its full commit).

---

## 17. Build, CI and distribution

- **Workspace and tooling:** a pinned toolchain (D-005); `cargo xtask ci` mirrors CI locally (D-020).
- **CI** (D-016, D-041):
  - lint: fmt, repo checks, cargo-deny, and clippy for the Windows target from Linux (without default features: wasmtime and ring compile C there); `cargo xtask ci` also runs clippy for macOS arm64 when that target is installed;
  - clippy, tests and a daemon smoke test (`new -d`, `ls`, `msg`, `kill-server`) on x86_64 Linux, aarch64 Linux, macOS arm64 and Windows x86_64; the Linux runners install bubblewrap and require the agent sandbox (D-061), the Windows runner requires the AppContainer (D-108), the macOS runner Seatbelt (D-169), whose tests also run on macOS 15 and 27 (job `seatbelt`);
  - zigbuild cross-builds; a fuzz smoke pass; the performance budgets;
  - the sample WASM widget built from source for `wasm32-wasip2`, with the widget tests run against it;
  - images (`images.yml`, D-074–D-076): the x86_64 and aarch64 virt images built with Buildroot and booted in QEMU, on changes to the image, the console or the workflow, weekly and on demand (the Pi images on demand), with the images, screenshots, serial logs and the `legal-info` report kept;
  - local models (`models`, D-065–D-068): real pulls from the Hugging Face Hub (a 260K-parameter GGUF and all-MiniLM-L6-v2), llama.cpp's release installed through mise, chat (plain and streamed) and embeddings (semantic similarity checked) through the router, the agents' `local` provider starting it, then stop, `rm` and `gc`;
  - the agent CLIs (`agents.yml`, D-095, D-098): Claude Code and Codex CLI installed by `termos agent install` on Linux x86_64 and aarch64, macOS and Windows, both run, and both complete an MCP handshake with `termos mcp serve` (Claude Code's `mcp list`; Codex's `exec` against a refusing stand-in model server), checked in TermOS's audit log; TermOS's skills are installed with them, and the requests each sends a recording stand-in model server (a fixture key for Claude Code, in two accounts) must list them; the harness runs a plan through both (the stand-in plans; Codex is refused and the review falls back to Claude Code) and its hand-off log verifies; Google's Antigravity CLI (D-156) is installed, asked whether somebody is signed in, and lists TermOS's MCP server; on Linux Claude Code then runs in TermOS's sandbox with its own inside, both required, where a command and a hook try to write and read elsewhere, in two accounts and a continued conversation (`claude-box.sh`, D-159); nightly, on changes and on demand;
  - the dev rootfs and packages (`devroot`, D-110): on ubuntu-24.04 and ubuntu-24.04-arm, Debian 13's pinned layer is downloaded, checked, unpacked and entered with the runner's subordinate IDs, a package is searched, installed, run and removed with apt and a tool with mise through `termos pkg`, then upgraded and deleted; the Linux test runners add `uidmap` and a subordinate-ID range and require the dev rootfs test (`TERMOS_REQUIRE_DEVROOT`);
  - the language CI (D-053, D-056, `languages.yml`): `termos lang check` for every language on ubuntu-24.04 and ubuntu-24.04-arm, nightly, on developer-environment changes and on demand; Rust, Python and Go on x86_64 on every push.
- **What CI runs of others (D-165):** every action by its full commit, moved by Dependabot a week after a release at the earliest; tools by a checksum or from their source by its lock file (`.github/requirements/`, `fallback: none`); no checkout leaves its token behind. Text that somebody types in when starting a workflow reaches scripts as a variable only.
- **Test builds** on every push (D-041): Linux x86_64/aarch64 (glibc 2.31) and macOS arm64 `.tar.gz`, Windows x86_64 `.zip` (static C runtime), each with a `BUILDINFO.txt`, kept 14 days. The Linux builds are downloaded and smoke-run on matching runners.
  - static musl builds for x86_64 and aarch64 Linux next to the glibc ones, smoke-run and held to the same performance budgets (`perf-musl`, D-079).
- **Releases** (`release.yml`, D-077): a `v<version>` tag matching the workspace version builds the hosted binaries (Linux glibc and musl, macOS arm64 and x86_64, Windows), every image with its update bundle and license report, then a draft GitHub release with `SHA256SUMS` and build provenance attestations. Two jobs run for a tag only (D-165): `sign` signs the update bundles with the owner's key, from an environment that asks the owner, on a machine where nothing of the build ran; `publish` alone has a token that can write, and no checkout. Run by hand, or changed on a branch, it rehearses with a token that only reads: the same files as a workflow artifact, images optional, development keys. No job of it uses a cache. docs/releasing.md, with the protections the owner sets on GitHub.
- **Packages (D-125, D-126):** the release also carries `.deb` and `.rpm` files (cargo-deb and cargo-generate-rpm over the release's glibc builds, with the completions and man page from `termos completions` and `termos man`), each installed on clean Ubuntu, Debian and Fedora containers on x86_64 and arm64 first. A published release starts `packages.yml`: the Homebrew formula, Scoop manifest, winget manifests and AUR PKGBUILD are filled from `packaging/` and `SHA256SUMS`, installed on clean runners, and published by a job of its own, on another machine without downloaded tools (but for the pinned `wingetcreate`), only where the owner's secret for that channel exists. `flake.nix` builds TermOS from source with the pinned toolchain. docs/installing.md.

---

## 18. Platform support (initial targets)

| Platform | Hosted | Bare metal | Notes |
| --- | --- | --- | --- |
| x86_64 Linux | Tier 1 | Tier 1 (UEFI + BIOS) | |
| aarch64 Linux | Tier 1 | Tier 1 (generic UEFI) | |
| macOS (arm64, x86_64) | Tier 1 | — | Agent sandbox: Seatbelt (D-169) |
| Windows 10 1809+ / 11 (x86_64, native) | Tier 2 | — | Windows Terminal or another VT console; named pipes and ConPTY (the zip ships a newer one, D-107). Sandboxes: an AppContainer for agents (D-108), one for each plugin (D-170) |
| WSL2 | Tier 2 | — | |
| Raspberry Pi 5 / 4 | Tier 2 (on Pi OS) | Tier 1 images | Latency budget 33 ms on Pi 4 |
| Raspberry Pi 3 / Zero 2 W | Best effort | Best effort | 512 MB–1 GB RAM limits dev tools and local models |
