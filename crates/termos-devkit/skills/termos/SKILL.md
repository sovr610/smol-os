---
name: termos
description: Use the TermOS terminal desktop you are running in (the TERMOS environment variable is set). Use it to start dev servers, watchers, log tails and REPLs in their own TermOS pane instead of blocking your shell, to run a build or a test in a pane the user can watch and wait for its exit status, to wait for a text or for another agent, to read those panes' output later, to show the user a file, picture or Markdown document, to post a desktop notification when long work finishes, and to copy text to the user's clipboard.
---

# Working inside TermOS

TermOS is the terminal desktop you are running in: tiled and floating panes,
workspaces, apps such as a file manager and Markdown viewer, and AI agents of
its own. First check that `TERMOS` is set in your environment
(`TERMOS_PANE` is the id of your own pane). If it is not, you are not in
TermOS and nothing here applies.

You reach TermOS in two ways:

- **Its MCP server** (named `termos`), when it is registered with you: the
  tools `list_panes`, `read_pane`, `read_output`, `open_pane`, `run_in_pane`,
  `wait_for_pane`, `send_to_pane`, `open_file`, `run_command`, `notify` and
  `copy_to_clipboard`. Prefer these: they work also when your shell is in a
  sandbox of your own.
- **The `tos` command**, in any shell inside TermOS. `tos --help` lists every
  verb; every `termos` subcommand works through it too. In a sandboxed shell it
  may not reach TermOS.

The user can put all of you into TermOS's sandbox. Then only what lists, reads
and waits for panes works, in both ways; the rest is refused with the reason.
Tell the user what you need instead of looking for another way.

In such a window TermOS can also stand between you and the network. A connection
that ends with "403" or "is not allowed yet" may wait for the user, whom TermOS
asks in the command center (Ctrl+B, then C). Say which address you need and what
for, go on with something else, and try again after their answer.

## Long-running programs get their own pane

Do not block your shell on a program that keeps running: a dev server, a file
watcher, `tail -f`, a REPL, a long benchmark. Start it in a pane beside
yours, where the user can watch it, and read its output when you need it.

| To | MCP tool | Shell |
| --- | --- | --- |
| Start a program in a new pane | `open_pane` with `command: ["npm", "run", "dev"]` (`place`: `auto`, `right`, `down`, `float`) | `tos run -p npm run dev` (prints the new pane's id; `--float` for a floating window) |
| List the panes | `list_panes` | `tos panes` (`*` marks yours) |
| Read a pane's last lines | `read_pane` with `pane` and `lines` | `tos read ID -n 100` |
| Find the first error in a long output, by the run's id that TermOS gave you | `read_output` with `run` and `search` | (none) |
| Type into a pane (a REPL, a prompt) | `send_to_pane` with `pane`, `text` and `enter: true` | (none) |

Keys and passwords a pane shows come back masked. Read a pane again after a
change (a rebuild, a restart) rather than assuming what it shows. A pane that
was opened this way closes when its program exits, and its output is gone after
that. For a command that ends, use the next section.

## Commands the user can watch, and waiting

Run a build, a test run or a deployment in a pane when the user should see it,
when it takes minutes, or when it may ask them for a password. For anything
short, your own shell is simpler.

| To | MCP tool | Shell |
| --- | --- | --- |
| Run a command in a pane and get its exit status | `run_in_pane` with `command: "make test"` | `tos run --wait make test` (its status is that of the command) |
| Wait for a server to be ready | `wait_for_pane` with `pane` and `text: "listening on"` (a regular expression) | `tos wait ID --text 'listening on'` |
| Wait for the command in a pane | `wait_for_pane` with `pane` | `tos wait ID` |
| Wait for another agent's turn to end | `wait_for_pane` with `pane` and `for: "agent"` | `tos wait ID --agent` |

- `run_in_pane` runs outside your sandbox, with the user's rights and
  environment: not with what you set in your shell, such as a virtual
  environment. Use it for what the user asked for, not to get around a refusal.
- The first line of the answer says how it stands: `exited`, `finished`,
  `text found`, `still running`, `needs input`, `closed`. On `still running`,
  call `wait_for_pane` again. The end of the output comes with it;
  `read_output` with the `run` has the rest.
- On `needs input`, tell the user to type the password into that pane. Never
  ask them for it, and never type one yourself.
- Never put `&` at the end of a command. For a server or a watcher, and for
  several commands at once, pass `wait_seconds: 0` and wait for each pane
  afterwards.
- Do not read a pane again and again to see whether something has ended: wait
  for it.
- In a shell pane, type one command at a time with `send_to_pane` and wait for
  its `block`: of several lines, only the end of the first is waited for.

Never type into a pane that you did not start, unless the user asked you to.
Never close the user's panes.

## Showing the user things

- **A file, by its kind**, opened in TermOS's viewer: pictures, Markdown,
  folders (in the file manager), text (in the user's editor). Use the
  `open_file` tool, or run `tos open PATH`. `tos open https://…` opens a web
  address in the user's browser. At a line: `run_command` with
  `file.edit PATH:LINE`.
- **A notification** when something long finishes or needs their attention:
  `notify` (with `level` `info`, `warn` or `error`), or
  `tos notify --level warn "the build is slow today"`. Keep it to one short
  line, and do not notify for every step.
- **The clipboard:** `copy_to_clipboard`, or `echo text | tos copy`, when the
  user asked for something to paste elsewhere.

## TermOS commands

`run_command` (or `tos` verbs) runs the commands of TermOS's palette, e.g.
`layout.select tiled`, `monitor.open`, `markdown.open README.md`,
`files.open .`, `center.open` (AI agents and the system, live). TermOS
refuses some: quitting, closing panes, the computer's power and lock, typing
into several panes at once, recording, layout files, saved commands, and
commits from a review. Change the user's layout or workspaces only when they
ask.

Useful `tos` verbs: `tos split right -- CMD`, `tos float -- CMD`, `tos zoom`,
`tos title NAME`, `tos layout NAME`, `tos workspace new`, `tos files [DIR]`,
`tos review` (the user's window on what changed here), `tos monitor`,
`tos center`, `tos usage`, `tos info` (this pane and session).
