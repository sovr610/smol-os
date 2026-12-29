# Writing TermOS plugins

A plugin is a separate program that TermOS starts and that talks to it
over a socket of its own. It can:

- open **windows** and draw styled text in them, and receive the keys and
  clicks they get;
- show a **status-line widget**;
- add **commands** to the palette (and to `termos msg`);
- post **notifications**.

Plugins can be written in any language: the protocol is newline-delimited
JSON-RPC 2.0. Rust plugins can use the `termos-plugin` crate.

## Installing and enabling

A plugin lives in its own directory:

On Windows the plugins directory is `%APPDATA%\termos\plugins`, and `exec`
names a program the same way (`["./clock.exe"]`, or `["python", "plugin.py"]`).

```text
~/.config/termos/plugins/clock/
├── clock           the program
└── plugin.toml
```

```toml
name = "clock"                  # must match the directory name
version = "0.1.0"
description = "A clock window and status widget"
exec = ["./clock"]              # with a "/": relative to this directory;
                                # a bare name ("python3") is found in PATH

[permissions]                   # everything is off unless asked for
windows = true                  # open, draw and close windows
status = true                   # a status-line widget
commands = true                 # palette commands
notify = true                   # notifications
network = false                 # reach the network from the sandbox
```

A plugin that needs a key from your environment names it, before `[permissions]`:
`env = ["WEATHER_API_KEY"]` (by default none). Other variables whose names look like a secret's
(`…KEY…`, `…TOKEN…`, `SSH_AUTH_SOCK`) are kept from it, in the sandbox or not; the
server log says which. TermOS before this version refuses a manifest with `env`.

A plugin runs **only** while it is listed in your config:

```toml
[plugins]
enabled = ["clock"]
```

- Saving the config starts newly listed plugins and stops removed ones.
- Plugins start with the server's first session.
- `termos msg plugin.list` shows which are running, with their windows,
  commands and widgets, and how well the [sandbox](#the-sandbox) holds each:
  `"sandbox"` is `full`, `partly` or `none` (`null` for the moment until TermOS
  knows).
- A plugin's stderr goes to the server log
  (`~/.local/state/termos/log/server.log.*`; on Windows
  `%LOCALAPPDATA%\termos\log`).

If a plugin exits or crashes, its windows, widget and commands disappear and
you get a notification. It is not restarted automatically; save the config
(or run `termos msg config.reload`) to start it again.

## The example plugin

```bash
cargo build --release -p termos-plugin --example clock
mkdir -p ~/.config/termos/plugins/clock
cp target/release/examples/clock ~/.config/termos/plugins/clock/
```

Add the `plugin.toml` above and `enabled = ["clock"]`. A clock window
appears, the status line shows `⏱ HH:MM`, and the palette gets "Show or
hide the clock (clock)". The clock shows UTC.

## Rust: the `termos-plugin` crate

```rust
use termos_plugin::{Event, Line, Plugin, Span};

fn main() -> Result<(), termos_plugin::Error> {
    // TERMOS_SOCKET, TERMOS_PLUGIN_TOKEN and TERMOS_PLUGIN_NAME are set by
    // the server when it starts the plugin.
    let mut p = Plugin::connect_from_env()?;
    let w = p.open_window("hello", &[
        Line::from("Hello!"),
        Line::Styled(vec![Span::new("green").fg("green").bold()]),
    ])?;
    p.set_status("hi")?;
    p.register_command("greet", "Say hello")?;
    while let Some(event) = p.next_event()? {
        match event {
            Event::Command { name, session } if name == "greet" => {
                p.notify(&format!("hello, {}", session.unwrap_or_default()))?;
            }
            Event::Key { window, key } if key == "q" => p.close_window(window)?,
            Event::Closed { window } if window == w => break,
            _ => {}
        }
    }
    Ok(())
}
```

- `next_event` blocks until something happens. It returns `None` when the
  server stops; the plugin should then exit.
- `next_event_timeout(d)` returns `Ok(None)` after `d` without an event,
  which suits clocks and monitors.
- The SDK depends only on serde, and works without an async runtime.

## The protocol

**Connecting:**
1. Connect to the endpoint in `TERMOS_SOCKET`: a Unix socket path on Linux
   and macOS, a named pipe (`\\.\pipe\termos-…`) on Windows, which you open
   like a file for reading and writing. (The server keeps several pipe
   instances waiting; if opening still fails with "all pipe instances are
   busy", wait a few milliseconds and try again.)
2. Send one JSON object per line. The first must be:

```json
{"jsonrpc": "2.0", "id": 0, "method": "hello",
 "params": {"version": 1, "kind": "plugin", "client": "myplugin 1.0",
            "token": "<TERMOS_PLUGIN_TOKEN>"}}
```

The endpoint is the plugin's own: only this `hello`, with this token, is let
in, and it goes when the plugin ends. It is not the session's socket: the
[control API](sessions.md#scripting-with-termos-msg) (`pane.open` and the like) is not
there. The token changes every time the server starts the plugin and admits one
connection at a time. Keep it secret.

**Requests (plugin → server)** need a `"id"`. Each gets a result or an
error.

| Method | Parameters | Result | Permission |
| --- | --- | --- | --- |
| `window.open` | `title`, `lines?`, `session?` | `{"window": id}` | windows |
| `window.draw` | `window`, `lines`, `title?` | `{}` | windows |
| `window.close` | `window` | `{}` | windows |
| `status.set` | `text` (a line, or `null` to remove) | `{}` | status |
| `command.register` | `name`, `description` | `{"command": "<plugin>.<name>"}` | commands |
| `notify.send` | `text`, `level?` (`info`, `warn`, `error`) | `{}` | notify |

- `window.open` opens a floating window in `session`, or by default in the
  session used most recently.
- A request without the permission fails with code `-32003`, and the
  message says what to add to `plugin.toml`.
- Command names use lowercase letters, digits, `-`, `_` and `.`. They can't
  shadow built-in commands.

**Notifications (server → plugin)** have no `"id"`:

| Method | Parameters |
| --- | --- |
| `window.key` | `window`, `key` in config notation: `a`, `Enter`, `C-x`, `M-Left` |
| `window.mouse` | `window`, `kind` (`down`, `up`, `drag`, `scroll-up`, `scroll-down`), `x`, `y` (cells, from the window's top left) |
| `window.resize` | `window`, `cols`, `rows` (also sent when the window first appears) |
| `window.closed` | `window`: the user closed it |
| `command.invoked` | `name` (without the plugin prefix), `session` |

**Text.** A line is either a string or a list of spans:

```json
["plain text",
 [{"text": "bold red", "fg": "red", "bold": true},
  {"text": " on blue", "bg": "#1e3a8a", "italic": true}]]
```

- Span fields: `text`, `fg`, `bg`, `bold`, `dim`, `italic`, `underline`,
  `reverse`.
- Colours are written as in the config: `"default"`, `"#rrggbb"`,
  `"colourN"`, or names like `"brightblue"`.
- Control characters are removed.

**Limits:**
- 16 windows per plugin;
- 1000 lines per window, 1000 columns per line;
- titles of 64 characters;
- 40-column status widgets;
- 64 commands.

## A complete plugin in Python

```python
import json, os, socket

endpoint = os.environ["TERMOS_SOCKET"]
if endpoint.startswith("\\\\.\\pipe\\"):  # Windows: a named pipe
    pipe = open(endpoint, "r+b", buffering=0)
    send, lines = pipe.write, pipe
else:                                    # Linux, macOS: a Unix socket
    sock = socket.socket(socket.AF_UNIX)
    sock.connect(endpoint)
    send, lines = sock.sendall, sock.makefile("rb")
next_id = 0

def call(method, params):
    global next_id
    next_id += 1
    send((json.dumps({"jsonrpc": "2.0", "id": next_id,
                      "method": method, "params": params}) + "\n").encode())
    while True:  # skip notifications that arrive before the answer
        msg = json.loads(lines.readline())
        if msg.get("id") == next_id:
            return msg

call("hello", {"version": 1, "kind": "plugin",
               "token": os.environ["TERMOS_PLUGIN_TOKEN"]})
call("window.open", {"title": "py", "lines": ["Hello from Python"]})
call("command.register", {"name": "ping", "description": "Ping"})
for raw in lines:  # notifications, until the server goes away
    msg = json.loads(raw)
    if msg.get("method") == "command.invoked":
        call("notify.send", {"text": "pong"})
```

The test suite runs a fuller version:
[`crates/termos-shell/tests/fixtures/hello_plugin.py`](../crates/termos-shell/tests/fixtures/hello_plugin.py).

## The sandbox

[What is protected on your system](sandbox.md) has it in a minute, also for agents.

On Linux and macOS, plugins run in the same sandbox as agents' commands (see
[agents.md](agents.md#the-sandbox)); on Linux when bubblewrap or Landlock is
available:

- The system is read-only. The only folders a plugin can write are its own,
  `$TERMOS_PLUGIN_DATA` (`~/.local/state/termos/plugins/<name>/`), and a
  temporary one. Its own directory, where it starts, is read-only.
- Credentials (`~/.ssh`, keyrings, cloud configs), the runtime folder and
  the sockets of other programs are hidden; only the plugin's own endpoint is
  left reachable.
- There is no network unless the manifest asks for it (`network = true`).
- On Linux some calls to the system's kernel are refused, such as those for
  containers, profilers and unusual sockets ([the list](agents.md#the-sandbox)).
- On macOS every Unix socket but the plugin's own endpoint is refused, also one that
  it makes itself, and so are servers on `127.0.0.1` without `network`. Where
  something is refused, it says "Operation not permitted". What a plugin starts can go
  on after it has ended, in the sandbox.

**Without bubblewrap** Landlock alone keeps a plugin from writing elsewhere, and
no more: it can read your files, and reach the session's socket and through it
all of TermOS. With neither, and where macOS's sandbox does not work, it can do all
that you can. TermOS tells you so when it starts the first one.

### On Windows

Each plugin runs in an **AppContainer** of its own, Windows's own app sandbox:

- It reads its own directory, what Windows lets every app read (the system,
  Program Files) and the folder of the program that runs it, such as Python's.
  Nothing else of your files, nor another plugin's.
- It writes only `%TERMOS_PLUGIN_DATA%` (`%LOCALAPPDATA%\termos\plugins\<name>`)
  and a temporary folder.
- It reaches its own endpoint, not the session's.
- With `network = true` it reaches the internet, but no devices in your own
  network and no servers on this computer. Without it, nothing.
- When it stops, all that it has started stops too.

**What stays open to it,** as to every app: what other programs let apps read, above all
parts of the registry (variables that you saved with `setx`, keys too, can be among them),
and perhaps the clipboard. Windows alone decides this, not TermOS. A plugin without
`network` cannot send any of it over the network.

**The program's folder** is the one it lies in, or the one around a `bin` or `shims`.
Of folders where many programs keep things (Downloads, Documents, `AppData\Local` and
the like) TermOS opens only the program's own file.

**The first start takes longer.** Windows opens a folder by changing the permissions
of every file in it: several seconds for Python's. TermOS says so, and does it
once. When you take the plugin off the list, TermOS takes them back.
`termos sandbox reset` takes back all that plugins and agents have; stop TermOS
first (`termos kill-server`), as plugins at work lose their files.

What works, and what does not:

| | |
| --- | --- |
| Programs (`.exe`) | work |
| Python | works, also `asyncio` and `subprocess`. `asyncio`'s own subprocesses and `multiprocessing` do not. Packages must be in Python's folder or in a virtual environment: those of `pip install --user` are not readable. |
| node | works, but cannot start other programs. TermOS starts it with `--preserve-symlinks --preserve-symlinks-main`, without which it does not begin there. `node_modules` made of links, as pnpm makes them, may not be found. |
| Stand-ins such as mise's and pyenv's | may not work: name the real program in `exec` |

**Where it cannot be had,** the plugin runs without a sandbox, as before, and TermOS
says why: Python from the Microsoft Store, a folder of another user's, a system that
allows no such sandbox. `plugin.list` then says `none`. A plugin that ends at once in
its sandbox leaves the reason in the server log.

**A plugin that has run in its sandbox is not started without one** later: it could
have broken that itself. TermOS says why. To let it run all the same, take it off the
list, save, put it back and save again.

### Without it

`[plugins] sandbox = false` turns the sandbox off (`true` is the default): plugins that
start from then on run without one. `TERMOS_PLUGIN_DATA` is set (and the folder made) either
way. On Windows what they have started still ends with them, and what was opened to
them before stays so until `termos sandbox reset`.

## Security

- Plugins run as you. Where `plugin.list` says `full`, the
  sandbox keeps them to their own folder, away from the network and from TermOS's control
  API. Elsewhere they can do what you can: also open panes and type into them, by
  way of the session's socket. Enable only plugins you trust.
- The manifest's permissions limit what a plugin can do *in TermOS* through its
  own endpoint: no windows without `windows`, and so on.
- Plugins never see your keys unless one of their windows has focus.
