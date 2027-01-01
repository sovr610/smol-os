# Sessions, detaching, SSH and scripting

TermOS works like tmux. A background **server** owns your sessions and
everything running in them. The `termos` you start in a terminal is a
**client** that shows one session. Close the terminal, lose the SSH
connection or press `C-b d`, and the session keeps running. Attach again,
from any terminal, and you're back where you left off.

## The basics

```bash
termos            # attach to the session "main" (creating it if needed)
```

- `C-b d` detaches. The client prints `[detached (from session main)]`.
- Run `termos` again to reattach.
- The server starts on its own the first time. It stops when its last
  session ends, when the last shell in it exits or after `termos kill-server`.

| Command | What it does |
| --- | --- |
| `termos` | Attach to `main`, creating it if needed |
| `termos new [-s NAME] [-d]` | New session, started in the current directory. `-d` creates it without attaching |
| `termos attach [-t NAME]` (`a`) | Attach to a session; without `-t`, the one used most recently |
| `termos remote HOST [-t NAME]` | The TermOS of another computer, over your ssh ([remote.md](remote.md#from-another-computer)) |
| `termos detach [-s NAME]` | Detach the clients of a session (inside a pane: this session) |
| `termos ls` | List sessions, and saved sessions that can be restored |
| `termos kill-session [-t NAME]` | End a session and everything in it (inside a pane: this session) |
| `termos kill-server` | Stop the server. Its sessions are saved and can be restored |
| `termos restore [NAMES…]` | Restore saved sessions |
| `termos msg METHOD [JSON]` | Call the control API (see below) |

Inside TermOS:

| Keys | What they do |
| --- | --- |
| `C-b d` | Detach |
| `C-b (` / `C-b )` | Previous / next session |
| `C-b $` | Rename the session |
| `Ctrl+Space` → "Switch to session …" | Jump to any session |
| `Ctrl+Space` → "New session" | Create a session and switch to it |

A session can be named or referred to by id: `$1`, `$2`, …, as shown by
`termos msg session.list`.

## Several terminals at once

Any number of terminals can show the same session. Keys from any of them
go to the session, and each terminal has its own palette, prompts and
key hints. When terminals differ in size, `[session] window-size` decides:

```toml
[session]
window-size = "latest"   # the terminal used most recently (default)
# window-size = "smallest"  # everyone sees everything
# window-size = "largest"   # smaller terminals see the top-left part
```

A terminal that shows only a part answers no agent: with `latest`, its first
key makes everything fit and the next one counts; with `largest`, answer in the
[command center](center.md) on the larger one.

## Over SSH

`termos remote myserver` shows the TermOS of another computer in this
terminal and comes back by itself when the connection was lost:
[remote.md](remote.md#from-another-computer). Or run TermOS on the remote
machine and attach to it there:

```bash
ssh -t myserver termos
```

- `-t` gives the remote `termos` a terminal.
- When the connection drops, your session keeps running on `myserver`.
  Reconnect with the same command.
- **Slow links:** TermOS sends only the cells that changed. It never queues
  frames for a slow connection: the next frame waits until the previous one
  was written, and then shows everything that changed since.
- **Copying:** text copied in copy mode reaches your local clipboard through
  OSC 52, if your local terminal allows it. Many do; tmux users may need
  `set -g set-clipboard on` if a local tmux sits in between.
- **Several independent servers** on one machine: use `-L NAME` (for example
  `termos -L work`). Each name has its own socket, sessions and snapshots.

The socket is `$XDG_RUNTIME_DIR/termos/<name>.sock`, or
`$TMPDIR/termos-<uid>/<name>.sock` where there is no runtime directory. It
is readable only by you, and the server refuses connections from other
users. `-S PATH` uses a socket path of your choice.

On Windows the server listens on a named pipe,
`\\.\pipe\termos-<hash>-<name>`, that only your user can open; the client
also checks that the server really runs as you before sending anything.
`-S` takes a pipe path there.

## After a crash or a reboot

TermOS saves each session's layout to
`~/.local/state/termos/sessions/<server>/<session>.json` (Windows:
`%LOCALAPPDATA%\termos\sessions\…`):

- the workspaces, splits and floating windows;
- each pane's directory and the program running in front.

It saves a couple of seconds after the layout changes, and when the server
stops. The file is deleted when you end the session yourself, so only
sessions that were interrupted come back.

When a new server finds saved sessions, it asks in the status line:

```
Restore session main saved at 14:02? (y/n)
```

- **`y`:** each pane gets a shell in its old directory.
  - Programs on the restore list are started again in that shell, so
    quitting them leaves you at a prompt.
  - Other programs are named in a notification ("not restarted: cargo"),
    so you know what to start yourself.
  - App windows come back in their places, showing what they showed at
    the last save: the file manager's folder, the picture or markdown file
    being viewed, the system monitor, settings, clipboard history, the
    command center and the usage page, reviews (without their comments) and
    the list of what the agents did. Agent conversations come back with
    `agent.resume`; the tutorial, notifications and harness windows are
    not reopened.
  - Claude Code, Codex and Gemini CLI come back in their panes, in the
    same account and folder, continuing their conversation
    ([attention.md](attention.md#agents-come-back-after-a-restore)).
    Antigravity CLI's window comes back without it: `/resume` there brings it
    back. With `agy` on `restore-programs` one that you typed into a shell comes
    back in the same way.
- **`n`:** the saved sessions are kept. Restore them later with `termos restore`
  or the palette command "Restore saved sessions". `termos ls` shows them.

Programs are started again, not resumed: a long build or a REPL's state is
gone, as with tmux-resurrect.

```toml
[session]
restore = "ask"          # always | ask | never
restore-programs = ["vim", "nvim", "less", "man", "htop", "top"]
save-scrollback = false  # also save each pane's text
scrollback-lines = 2000
snapshot-delay-ms = 2000
restore-agents = true    # Claude Code, Codex and Gemini CLI continue
```

**Privacy:**
- Snapshot files are readable only by you.
- A command line is saved only for programs on `restore-programs`. For
  anything else only the program's name is kept, so a password typed as a
  command-line argument never reaches the disk.
- Pane text is saved only with `save-scrollback = true`.
- For an agent, the snapshot holds its CLI, account and conversation id,
  never the conversation.
- For an app window, the snapshot holds the command that reopens it, such
  as `files.open ~/projects` or `markdown.open ~/notes/todo.md`: a folder
  or file name, never what is in it.

## Scripting with `termos msg`

`termos msg METHOD [JSON]` calls the server's JSON-RPC control API and
prints the result as JSON.

**Inside a TermOS pane** it talks to that pane's server and acts on that
pane's session unless you pass `"session"` yourself. TermOS sets
`$TERMOS=<socket>,<server pid>,$<session id>` in every pane for this.

```bash
termos msg session.list
termos msg pane.list
termos msg pane.split-right                    # any palette command is a method
termos msg layout.select '{"arg": "tiled"}'    # commands with an argument
termos msg command.run '{"command": "workspace.select 2"}'
termos msg notify.send '{"text": "build finished", "level": "info"}'
termos msg pane.send-text '{"pane": 3, "text": "make test\r"}'
termos msg pane.send-keys '{"keys": ["C-c"]}'
termos msg session.new '{"name": "logs"}'
termos msg session.rename '{"session": "logs", "name": "tail"}'
termos msg client.detach '{"session": "main"}'
termos msg server.info
```

| Method | Parameters | Result |
| --- | --- | --- |
| `server.info` | — | pid, version, protocol, sockets, counts, restorable sessions |
| `server.kill` | — | stops the server (sessions are saved) |
| `config.reload` | — | re-reads config.toml |
| `session.list` | — | id, name, workspaces, panes, clients, created |
| `session.new` | `name?`, `cwd?` | id, name |
| `session.kill` | `session?` | the name |
| `session.rename` | `session?`, `name` | the new name |
| `session.saved` | — | saved sessions not running |
| `session.restore` | `names?` | restored and failed names |
| `client.list` | — | id, session, size |
| `client.detach` | `session?` | how many were detached |
| `pane.list` | `session?` | id, session, workspace, name, title, kind, cwd, size, floating, focused; `waiting` when it is marked (`needs-you`, `done`, `failed`); `status` of an agent or a program that says how it stands: `state` as in `agents.list`, `seconds` in it, `asks`, and `progress` in percent; `ended` and `exit` for a pane that [stayed](#panes-that-stay) |
| `pane.open` | `argv`, `where?` (`auto`, `right`, `down`, `float`), `pane?`, `cwd?`, `env?`, `keep?`, `focus?`, `log?`, `session?` | runs a program in a new pane beside `pane`, and gives the new one's id (below) |
| `pane.read` | `pane`, `lines?`, `session?` | the last lines of a pane, and its shell's last command with its output and status |
| `pane.send-text` | `pane?`, `session?`, `text` | types text into a pane (default: the focused one); forbidden while its agent [waits for your answer](attention.md#an-agent-needs-you). Where the shell marks its commands, `block` is the number of the command it was typed into |
| `pane.send-keys` | `pane?`, `session?`, `keys` | sends keys in config notation (`C-c`, `Enter`, `M-x`); the same rule |
| `pane.wait` | `pane`, `for` (`exit`, `command`, `text`, `agent`), `block?`, `pattern?`, `timeout?` (seconds) | answers when that has happened (below) |
| `pane.focus` | `pane` | shows a pane in its session |
| `pane.kill` | `pane` | closes a pane without asking |
| `agents.list` | `session?` | every agent TermOS knows, those that need you first: `kind`, `cli`, `account`, `session`, `pane`, `folder`, `state` (`asking`, `failed`, `finished`, `working`, `idle`, or `running` where nothing tells), `seconds` in it, in `asks` the kind of question (`permission`, `question`, `plan`, `sign-in`, `address`, `other`), and `progress` in percent where it says so. Not what it asks, and no method answers it |
| `notify.send` | `text`, `level?`, `session?`, `outside?` | shows a notification; with `outside` also one of the system, where the terminal can and the settings allow it |
| `command.run` | `command`, `session?` | runs a named command |
| `plugin.list` | — | plugins, their windows, commands and widgets, and how well the sandbox holds each |
| `gate.open` | `pane`, `preset`, `cli`, `folder`, `account?`, `record?` | an endpoint for a sandboxed program in a pane: see [below](#from-a-sandboxed-window). It is there as long as the connection that asked for it, so not with `termos msg` |
| `agent.reach` | `gate`, `who`, `host`, `port`, `leads_to?`, `is_here?`, `why?` | asks the user whether the program with this endpoint (`gate`) may go there ([more](agents.md#a-window-that-asks-before-a-new-address)). It answers when they have, with `allow`, `always` or `deny`; no method can. For `termos agent external` |

`session` is a name or an id (`$1`). Without it, a method acts on the
session used most recently.

**Errors** are printed to stderr with a non-zero exit status. They are
JSON-RPC errors with these codes:
- `-32601`: unknown method;
- `-32602`: bad parameters;
- `-32004`: no such session or pane;
- `-32003`: forbidden;
- `-32001`: protocol version mismatch.

**Other languages:** the protocol is plain JSON lines over the Unix socket.
1. Connect.
2. Send `{"jsonrpc":"2.0","id":0,"method":"hello","params":{"version":1,"kind":"control"}}`.
3. Then send one request per line.

### From a sandboxed window

An agent CLI's window [in the sandbox](agents.md#in-the-sandbox) does not reach the
session's socket. `termos agent external` opens an endpoint of the window's own for it
(`gate.open`), which `$TERMOS` names in there. `termos` and `tos` use it by themselves.
It answers:

- `pane.list`, `pane.read` and `pane.wait`, for every pane. Keys in what they show are
  masked, and `[agents.termos-mcp] deny` counts (`list_panes`, `read_pane`,
  `wait_for_pane`);
- `agent.event`, `agent.ask`, `agent.running` and `agent.not-kept`: what the CLI's hooks
  report. Whatever they say of the pane, the CLI, the account and the folder, it counts
  for this window;
- `server.info`, without the path of the session's socket.

Everything else is refused with `-32003`, and it takes no terminal: `tos panes` and
`tos read 3` work in there, `tos split` does not. The endpoint goes when the window ends.
Windows that were open before an update of TermOS keep the session's socket until you
close them.

### Waiting for a pane

`pane.wait` keeps the connection open until there is an answer, without asking
again and again. `tos wait` and `tos run --wait` use it ([tos.md](tos.md)).

```bash
termos msg pane.wait '{"pane": 7, "for": "exit", "timeout": 60}'
```

It prints `{"state": "exited", "exit": 3, "pane": 7, "seconds": 12.5}`;
`seconds` is how long you waited.

| `for` | Waits until | `state` in the answer |
| --- | --- | --- |
| `exit` | the pane's program has ended | `exited`, with its status in `exit` (128 and the signal's number when a signal ended it) |
| `command` | a command in its shell has ended: the first from `block` on, else the one that runs or ran last | `finished`, with `exit`, `block` and `ran` (seconds). In a pane that was opened with a program, that is its command: `exited` |
| `text` | it prints a line that matches `pattern`, a regular expression | `text`, with the `line` (keys masked) |
| `agent` | its agent has ended its turn or needs you | `finished`, `failed`, `idle`, `asking`, or `ended` when the agent is gone |

Whatever you wait for, the answer can also be:
- `exited`: the pane's program ended first;
- `closed`: somebody closed the pane;
- `timeout`: the time is up. What runs there goes on;
- `needs-input`, with `asks: "password"`: the program asks for a password.
  TermOS also marks the pane as one that needs you. You hear of each question
  once: wait again, and the next answer comes when something else happens. On
  Windows only the text of the question tells it.

More about them:
- **Commands:** the shell has to [mark them](attention.md#command-blocks).
  Where it does not (`sh`, cmd), `command` is refused at once. `exit` is `null`
  when the shell does not say how a command ended (bash before 4.4, as macOS
  has it). A shell takes each line you send as a command of its own, and
  `block` is the first. In a pane that [stays](#panes-that-stay) only its
  program's end counts, whatever marks that prints, unless you give a `block`.
- **Text:** in a shell, what the command prints counts, from `block` or from
  the one that runs or ran last, and not the line that was typed. When that
  command ends without it you get `finished`. In a shell that marks nothing,
  only what is printed from now on counts. A line is searched as you get it,
  with keys masked. In a pattern, `\w`, `\d` and `(?i)` know ASCII letters
  only, and very large patterns are refused.
- **Agents:** one that has not told TermOS what it does is refused
  ([attention.md](attention.md)). After a message sent with `pane.send-text`
  the wait begins with the turn that this starts.
- **How a program ended** is known for a while after its pane has closed, so
  you can open a pane and then wait for it.
- If the server stops, you get an error. Other requests need a connection of
  their own meanwhile. Closing the connection, or only its sending side, ends
  the wait, and so do more than 16 requests behind it on the same connection.
  At most 64 can wait at once.

### Panes that stay

`pane.open` with `"keep": true` (`tos run --keep`) opens a pane that stays when
its program has ended. It shows how it ended (`✓ ended`, `✗ ended (2)`), and
you can read it, scroll it and close it like any other. With
`"focus": false` you stay where you are: the focus, the workspace and a zoomed
pane do not change, and the new pane floats when there is no room beside the
other one.

At most 8 of them stay for each pane they were opened from. A new one takes the
place of one that has ended and was read (`pane.read`, `tos read`), or, when
there are 8, of one that worked. One that failed and was not read stays until
you close it, and so does one you are in, or left the focus in. When the pane
they were opened from is closed, those that were read go one by one, each time
another pane that stays is opened.

With `log`, the command line as people know it, TermOS also keeps all that the
program prints, with keys masked, as it keeps the output of its own runs: the
last 50, for 7 days. The answer has the id in `run`, and so has
`pane.wait` when a pane that stays has ended. Agents read it with
`read_output`.

Panes that stayed do not come back with a [restored](#after-a-crash-or-a-reboot)
session.
