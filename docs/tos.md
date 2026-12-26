# `tos`: TermOS from your shell

Every TermOS pane has a `tos` command. It works the same in PowerShell, cmd,
bash, zsh and fish, on Linux, macOS and Windows, and it acts on the pane you
type it in.

```bash
tos split right -- htop
```

```bash
echo "remember this" | tos copy
```

```bash
tos notify --level warn "the build is slow today"
```

`tos` on its own, or `tos --help`, lists everything.

## Panes and windows

| Command | What it does |
| --- | --- |
| `tos split [auto\|right\|down] [-- COMMAND…]` | Splits this pane; with a command, runs it in the new pane |
| `tos run [--float] [--keep] COMMAND…` | Runs a command in a new pane beside this one, or in a floating window. The pane closes when the command has ended; with `--keep` it stays, with its exit status |
| `tos run --wait COMMAND…` | The same, and waits until the command has ended: its exit status is that of `tos` |
| `tos wait ID` | Waits until the command in another pane has ended ([below](#waiting)) |
| `tos float [-- COMMAND…]` | Floats this pane (or tiles it again); with a command, opens a floating window running it |
| `tos panes` | Lists this session's panes: id, workspace (its number on the tab), kind, how an agent or a program there stands (`working 42%`, `asking`), title, folder (`*` marks this one) |
| `tos read [ID] [-n LINES]` | Prints the last lines of a pane's text (this pane's without an id), its scrollback and screen, with keys and passwords masked |
| `tos read [ID] --command` | Prints the pane's last command, its output and its exit status, where the shell marks commands ([attention.md](attention.md#command-blocks)) |
| `tos zoom` | Zooms this pane, or unzooms it |
| `tos close` | Closes this pane (after asking) |
| `tos title NAME…` | Names this pane; `tos title` with no name shows the program's own title again |
| `tos layout NAME` | Picks a layout: `tiled`, `even-horizontal`, `even-vertical`, `main-vertical` or `main-horizontal` |
| `tos workspace N\|new\|next\|prev` | Goes to a workspace, or makes a new one |
| `tos menu` | Opens the TermOS menu |
| `tos palette` | Opens the command palette |

## Files and apps

| Command | What it does |
| --- | --- |
| `tos open PATH` | Opens a file by kind: pictures and markdown in their viewers, folders in Files, the rest in your editor |
| `tos open https://…` | Opens a web address in your browser (where there is one) |
| `tos files [DIR]` | Browses a folder (this one by default) |
| `tos review [DIR] [--since BRANCH]` | What changed in a git folder since its last commit, or since a branch ([review.md](review.md)) |
| `tos monitor` | The system monitor |
| `tos center` | The command center: AI agents and the system, live and over time ([center.md](center.md)) |
| `tos settings` | Settings |
| `tos clipboard` | The clipboard history |
| `tos network`, `tos updates` | The network and updates windows |
| `tos notifications`, `tos keys`, `tos tutorial` | The notification center, every key, the tutorial |
| `tos about` | About TermOS: the version, where its files are, the licence |
| `tos theme NAME` | Picks a theme: `dark`, `light`, `high-contrast` or `auto` |

Relative paths are relative to the folder you are in.

## The clipboard and messages

| Command | What it does |
| --- | --- |
| `tos copy TEXT…` | Copies the text, or what is piped in (`git log -1 \| tos copy`) |
| `tos paste` | Prints the last thing copied (`tos paste > notes.txt`) |
| `tos notify [--level info\|warn\|error] TEXT…` | Shows a message in the status line and the notification center |
| `tos notify --when-done` | Says when this pane's command finishes, however long it takes: put it in front (`tos notify --when-done; make`), or alone for the next command ([links.md](links.md#tell-me-when-it-is-done)) |

`tos copy` puts the text in TermOS's clipboard history and, like any copy in
TermOS, in your terminal's clipboard.

`-p` on `tos run`, `tos split` and `tos float` prints the new pane's id, for
`tos read`:

```bash
id=$(tos run -p npm run dev)
tos read "$id" -n 40
```

Coding agents use these through TermOS's skills ([skills.md](skills.md)).

## What a script is doing

A script can say how it stands, as coding agents do: on its tab, in the
[command center](center.md), and with a toast when it needs you or fails
([attention.md](attention.md#what-programs-say-themselves)).

```bash
tos status working --progress 40 --msg "Copying photos"
```

| Command | What it says |
| --- | --- |
| `tos status working` | It works. `--progress N`: how far it is, in percent |
| `tos status blocked` | It waits for you. `--kind permission\|question\|auth`: for what |
| `tos status done`, `tos status error` | How it ended. Shown until you have seen it |
| `tos status idle` | It has nothing to do |
| `tos status clear` | Takes back what was said |

- `--title T` is what the work is called, `--msg M` one line about it. TermOS
  shows both, after the name of the program that runs there.
- `--id ID` speaks of a part of the work, such as `deploy/eu`. Parts show only
  while they are blocked, or failed and you have not seen it; the rest is said
  without an id.
  `tos status clear --id deploy` takes back `deploy` and all below it.
- `working`, `blocked` and `idle` end with the shell's next prompt. So put it
  into the script, or on the same line: `tos status working; make`.
- It writes a few bytes to the terminal it runs in and asks no server. It
  works in other terminals that read them too, and over SSH where `tos` is
  installed. Elsewhere this does the same:

```sh
printf '\033]7501;state=working:msg=%s\033\\' "$(printf %s Copying | base64)"
```

- On Windows it is not known yet whether the console lets it through.

## Waiting

`tos run --wait` lets a script see a command work in a pane of its own, and
go on when it has ended:

```bash
tos run --wait make test && tos notify "the tests pass"
```

`tos wait ID` does the same for a pane that is there already, and ends with the
status of the command that runs in it, or ran last. When that is a shell, it has
to mark its commands ([attention.md](attention.md#command-blocks)): bash, zsh,
fish and PowerShell do in TermOS.

| With | Waits until |
| --- | --- |
| `--text PATTERN` | a line matches this regular expression, and prints the line |
| `--agent` | the agent there has ended its turn or needs you, and prints `finished`, `idle`, `failed`, `asking` or `ended`; the status is 0 for the first two |
| `--timeout SECONDS` | the time is up, at the latest |

```bash
id=$(tos run -p npm run dev)
tos wait "$id" --text 'Local: .*http' --timeout 60 && tos open http://localhost:5173
```

- **Exit status:** 124 when the time was up, 125 when the pane is gone, and 1
  when the command ended without the text or nothing says how it ended. A
  command that a signal ended has 128 and the signal's number.
- **Ctrl+C** ends only the waiting; the command goes on.
- **A password:** when the command asks for one, `tos` says in which pane to
  type it, and waits on.

How it works, and what else can be waited for:
[sessions.md](sessions.md#waiting-for-a-pane).

## AI agents

| Command | What it does |
| --- | --- |
| `tos ai` | A new conversation with TermOS's agent |
| `tos ai claude`, `tos ai codex`, … | Claude Code, Codex CLI and the other command-line agents of `termos agent presets`, in a window |
| `tos harness [GOAL…]` | The harness in this pane's folder; with a goal, it plans it ([harness.md](harness.md)) |

## Everything else

Any `termos` command works through `tos` too:

```bash
tos lang install go
```

```bash
tos task test
```

```bash
tos create rust-cli hello
```

`tos edit FILE`, `tos git`, `tos ls`, `tos agent …` and the rest behave like
their `termos` versions. Two names are both: `tos layout tiled` arranges the
panes and `tos layout open|save|list|edit` is `termos layout`; `tos settings`
opens Settings and `tos settings export|import` is `termos settings`.

## How it works

TermOS keeps a `tos` link to itself in its data folder
(`~/.local/share/termos/bin/` on Linux and macOS,
`%LOCALAPPDATA%\termos\data\bin\` on Windows) and puts that folder first on
every pane's `PATH`. On Windows the link is a hard link or a copy of
`termos.exe`, remade when TermOS is updated. `tos` finds its server and pane
from the `TERMOS` and `TERMOS_PANE` variables every pane has, so it only works
inside TermOS. Outside, it says so.

Names given with `tos title` (or Rename in a pane's menu) are not saved with
the session yet.

Layouts, saved commands and recordings have `termos` subcommands of their
own (`termos layout`, `termos snippet`, `termos play`): see
[layouts.md](layouts.md).
