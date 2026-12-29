# The sandbox: what is protected on your system

An AI agent, a test and a plugin are programs. Started as usual, a program can read
every file of yours, your keys too, change them, and send them away. A **sandbox** is a
fence that your system puts around a program: it works in your project, and what is
outside stays closed.

TermOS uses the sandbox that your system has. How much that holds differs, so look
here once.

## What do I have?

```sh
termos sandbox status
```

Run it in a pane. In the window of an agent CLI that is in the sandbox itself, it tells of
in there.

| It begins with | You have | What to do |
| --- | --- | --- |
| `sandbox: bubblewrap` | Linux, all of it | nothing, unless the line says that something is too old |
| `sandbox: Landlock only` | Linux, a part: programs cannot change your files, but they can read them | install bubblewrap: `sudo apt install bubblewrap`, `sudo dnf install bubblewrap`. On [Ubuntu 24.04](agents.md#on-ubuntu) one command more |
| `sandbox: Seatbelt` | macOS, all of it | nothing |
| `sandbox: AppContainer` | Windows, all of it | nothing |
| `no sandbox` | nothing: TermOS asks you before every command of its agent | on Linux as above. On macOS the line says why: TermOS itself was started in a sandbox, for example |

## What is protected

| | Linux with bubblewrap | Linux with Landlock only | macOS | Windows |
| --- | --- | --- | --- | --- |
| **Commands of TermOS's agent,** and the MCP servers it starts | in the sandbox | in half a sandbox, and every command asks | in the sandbox | in the sandbox |
| **A project's checks** (`termos check`) | in the sandbox | TermOS asks once for each project, then they run without | in the sandbox | in the sandbox |
| **Plugins** | in the sandbox | in half a sandbox, and TermOS tells you | in the sandbox | each in a sandbox of its own; where one cannot start in it, TermOS tells you |
| **Windows of Claude Code, Codex and other agent CLIs** | not by itself. Switched on: in the sandbox | not by itself. Switched on: in half a sandbox, and the window says so | not by itself. Switched on: Claude Code and Codex use their own, which holds their commands only; the others are in TermOS's | not by itself. Switched on: in the sandbox, but what it writes into its own settings runs outside next time |
| **The same windows, asking you before each new address** | can be switched on | no: such a window does not start | no: such a window does not start | no: such a window does not start |
| **Claude Code in a plan** ([harness](harness.md)) | in the sandbox, and it reaches listed addresses only | not in TermOS's sandbox. TermOS asks before the project's own commands run | its own sandbox for its commands; any address for the rest | no sandbox. TermOS asks before the project's own commands run |
| **Codex in a plan** | its own sandbox | its own, where it starts | its own | its own |
| **Widgets** in the status line | in a sandbox of TermOS's, the same on every system | the same | the same | the same |

**In the sandbox** means: the program changes files in the project only, it does not see
your keys, sign-ins and what TermOS keeps about you, it cannot control TermOS or start
programs outside, and it has no network unless you or its settings gave it one. Windows of agent CLIs
have the network, as they need it. **Half a sandbox** means: it cannot change your other
files, but it can read them and reach TermOS.

What differs:

- **macOS:** `/tmp` is closed, and a check can reach a server on your Mac that started
  after the check began.
- **Windows:** the commands of TermOS's agent, checks and windows of agent CLIs share one
  sandbox. What was opened for one project stays open for the next: they can read and
  change the projects in which an agent or checks ran before, and the settings and sign-in of an
  agent CLI that you opened in the sandbox. `termos sandbox reset` closes all of it.

## What is never protected

- **What you start yourself:** a command in a pane, `make test`, a `claude` that you type
  into a shell.
- **The project.** A program in the sandbox may change it. What it changes there can run
  outside later: a script, a Makefile, a hook. Look at the changes first.
- **What a program sends to an address that it may reach.** Nobody looks at that.
- **What an agent CLI asks TermOS to run in a window** (`run_in_pane`): that runs outside,
  and the CLI asks you first, by its own rules. From a window in the sandbox it is refused.

## Switching it on and off

All of these are in [`config.toml`](getting-started.md#configuration). What stands here is
the default.

| | Setting | Other values |
| --- | --- | --- |
| Commands of TermOS's agent | `[agents.profiles.default]` `sandbox = "auto"` | `"required"`: no commands without one. `"off"`: none, and every command asks |
| Checks | on | `termos check --no-sandbox` leaves it out once |
| Plugins | `[plugins]` `sandbox = true` | `false` |
| An agent CLI's windows | `[agents.external.claude]` `sandbox = false` | `true` |
| … asking before a new address | off | **Settings → Developer → Claude Code asks first**, or `network = "ask"` beside `sandbox = true` |
| Claude Code in a plan | `[harness]` `claude-box = "auto"` | `"required"`: no task without one. `"off"` |
| … the addresses it reaches | `[harness]` `claude-network = "listed"` | `"record"` writes down where it goes. `"open"`: any |
| … its own sandbox for its commands | `[harness]` `claude-sandbox = "auto"` | `"required"`, `"off"` |

New windows, agents and plans go by a change; those that are open do not. A plugin that
runs does so when it starts next: take it off the list, save, put it back, save.

## Something does not work in there

First: run the command yourself in a pane. When it works there, it is the sandbox.

| You see | Why | What helps |
| --- | --- | --- |
| "Read-only file system", "Permission denied", "Operation not permitted", "Access is denied" | it writes outside the project | `write-paths = ["~/folder"]` in the agent's profile |
| a key, a sign-in or a login is missing; `git push`, `ssh`, `gh` and `docker` fail | these are hidden | do it yourself in a pane |
| "Could not resolve host", "Network is unreachable" | there is no network | tell the agent to ask for it. For checks, download what they need before (`npm install`, `cargo fetch`) |
| a command that needs a server on your computer fails | that server is outside | start it yourself, and let the agent ask for the network. On Windows that does not help |
| "is not allowed yet", or only "403", in a window that asks | TermOS has asked you | answer in the command center (`C-b C`), then tell the agent to try again |
| `refused: crates.io` in the log of a plan's task | the address is in no list | name it in `[harness]` `claude-hosts` |
| `perf`, `rr`, containers, another sandbox fail | the sandbox does not let them | run them in a pane, or a check with `--no-sandbox` |
| on Windows, `npm` or a test runner of node hangs or fails | node works only in part in there | run it in a pane, or the check with `--no-sandbox` |
| a plugin misses a key or the network | its `plugin.toml` does not ask for it | `env = ["NAME"]`, `network = true` ([plugins](plugins.md#installing-and-enabling)) |
| "bubblewrap is installed, but does not start here" | Ubuntu 24.04 forbids it | [one command](agents.md#on-ubuntu) |
| "`socat` is not installed" in a plan (Linux) | Claude Code's own sandbox needs it | `sudo apt install socat`, `sudo dnf install socat` |
| a check says "nothing runs: there is no sandbox here" | see [the first table](#what-do-i-have) | bubblewrap, or a yes when `termos check` asks |

Do not switch it all off for one command: a pane is outside already.

## More

- [Every detail for commands](agents.md#the-sandbox): Linux, [Ubuntu](agents.md#on-ubuntu),
  [macOS](agents.md#on-macos), [Windows](agents.md#on-windows)
- [Windows of agent CLIs](agents.md#in-the-sandbox), and
  [the question before a new address](agents.md#a-window-that-asks-before-a-new-address)
- [Checks](checks.md#what-the-sandbox-lets-them-do), [plugins](plugins.md#the-sandbox),
  [the harness](harness.md#what-the-agents-may-do), [widgets](widgets.md#the-sandbox)
- [Trust](trust.md) is something else: whether a project's own commands may start by
  themselves
