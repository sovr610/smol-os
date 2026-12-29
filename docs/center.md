# The command center

One window over everything TermOS runs: the AI agents and what they cost,
and the machine and its sessions. It shows what is happening now, keeps a
history, and lets you act.

Open it with any of these:

- the menu: **◆ Menu → Command center**;
- `C-b C`;
- `tos center` in any terminal;
- `center.open` in the command palette.

Switch tabs with a click, the number keys `1` to `4`, or Tab. Every action is
a button you can click and a key.

## Overview

The first tab has the most important things on one screen:

- **AI:** how many agents are in which state, and those that wait for you, with
  **[Allow]** and **[Deny]** where TermOS can pass your answer on;
- **Usage:** tokens and cost over the chosen range, and tool calls (and how
  many were refused);
- **Audit and models:** whether every audit log's chain verifies, and how
  many local models are installed and whether their router runs;
- **System:** CPU and memory, network traffic, the busiest processes, and
  how many sessions, panes and terminals are attached;
- **Charts:** CPU and tokens over the chosen range.

## AI

- **Agents,** one line each, those that need you first: TermOS's own, Claude
  Code, Codex and Gemini CLI in your panes (as far as their
  [hooks](attention.md#how-termos-hears-from-the-agents) tell), Claude Code's
  sessions in the background, and the harness's plan with the tasks that run
  now. Programs that [say themselves](attention.md#what-programs-say-themselves)
  how they stand are in it too, such as Antigravity CLI, an agent on another
  machine or your own script. A sign and a word say what each one does, with how
  far it is where it says so, and the number at the right for how long. Below the chosen one stands
  what it asks, or says of its work, and what you can do.
  See [the list of agents](#the-list-of-agents). With none, `n` starts TermOS's
  own, and `g` leads to [the ways to one](ai-start.md).
- **Usage by model** over the range: turns, tokens in and out, cost.
- **Tool calls** by decision (allowed, approved, denied, refused,
  cancelled) and the most used tools.
- **Audit:** every session's hash chain, checked; a broken chain is named.
- **Local models:** the router's address when it runs, and the models that
  are downloaded.
- **MCP servers** from your config, and **CLI agents** (Claude Code, Codex
  and the rest), with how many windows run each; a click opens one.
- **Claude Code and Codex CLI** usage is counted too, from their own logs
  (numbers only): their models appear as `claude-code/<model>` and
  `codex/<model>`, and their calls to TermOS's MCP server among the tool
  calls ([agents](agents.md#claude-code-and-codex-cli)).

Costs come from the prices your providers list or that you set
(`[agents.providers.<name>.prices]`); without a price, tokens are shown and
the cost is "–".

### The list of agents

```
 Agents  2 asking · 1 failed · 1 working
 ›● asking   claude@work   Fix the login             21m
     │ cargo test --workspace
     · runs outside the sandbox
     · the agent calls it: Runs all the tests
     · in: /home/you/app
     [Allow] [Deny] [Go] [Review]
  ● asking   codex         Add retries                2m
  ✗ failed   claude        Tidy up                   28m
  ⋯ work 42% codex         Write the docs            14m
```

**Choose** an agent with `↑` `↓`, the mouse wheel or a click. The choice stays
with the agent when the list changes. As long as you choose none, it is the
first one: answer it, and the next that asks is there.

| Button | Key | What it does |
| --- | --- | --- |
| **[Allow]** / **[Deny]** | `a` / `d` | Answers what the chosen agent asks, once |
| **[This window]** / **[Always here]** / **[No]** | `a` / `w` / `d` | Answers where a window may go on the network ([more](agents.md#a-window-that-asks-before-a-new-address)) |
| **[Show]** | `o` | Opens a question that is too long for the list |
| **[Go]** | `Enter`, `g` | Shows its pane or window, in another session too |
| **[Review]** | `v` | Opens the [review](review.md) of its folder |
| **[Stop]** | `s` | Ends its turn or task. For Claude Code, Codex and Gemini CLI that is Esc in their window, and only while they work: in a question Esc would be an answer. Not for Antigravity CLI, where only you press keys |
| **[Audit]** | | Opens that session's audit log (TermOS's own agent) |

**You allow what you see.**

- [Allow] and [Deny] are only there when all of the question is on the screen,
  and nothing lies over the window. A longer question opens with [Show]; there
  you can allow it once every line of it has been on the screen.
- What stands behind a bar (`│`) comes from the agent. A line that goes on
  below has a broken bar there (`┆`): it is no new line, which a shell would
  run as a command of its own.
- The other lines are TermOS's words, or from the CLI: "runs outside the
  sandbox", the subagent that asks, the folder. "The agent calls it" is the
  model's own description, and "with" are the other values the agent gave.
- What cannot be seen is written out, such as `\u{a0}` for a blank that is not
  one to a shell.
- Keys and passwords are hidden. Where more than a key could be hidden with
  them, there is no [Allow]: go to the agent and read it there.
- Your answer goes to that question alone. If it changed or went meanwhile,
  nothing is answered. The message says "sent", because the CLI has the last
  word. A few of Claude Code's questions take no yes from outside, such as
  those of a connector your organization guards: then the question still
  stands in its window, and TermOS does not hear of that.
- A key or a click may have been meant for something else. It answers only
  when the question, and this window in front, have been there for half a
  second in which you typed nothing. The same goes for the questions of
  TermOS's own agent and of the harness, in their windows.
- Every answer to Claude Code and Codex is written down first, in an audit log
  (`answers-…` in `termos audit list`): what was asked, by whom, and what you
  said. What cannot be written down is not allowed.

**What can be answered here**

- **TermOS's own agent:** its calls.
- **Claude Code:** commands, edits, web and MCP calls in its default, "accept
  edits" and plan modes. Its own question stays on its screen; the first
  answer counts. After about ten minutes you can only answer there.
- **Codex** (0.122 or later), when you and not its automatic reviewer decide:
  commands and patches. Codex shows its own question only when TermOS lets go.
  So TermOS holds it only while your keys go to another pane, and for a minute
  at most. Codex says "asking you in TermOS" meanwhile. A subagent of Claude
  Code may wait in the same way. In tmux inside a pane TermOS cannot tell
  where you are, and holds neither.
- **Any agent CLI** whose window [asks before a new
  address](agents.md#a-window-that-asks-before-a-new-address): here and nowhere else,
  whatever `answer-from-center` says. TermOS asks this itself, so all the words are its
  own but for the name of the address.
- **Nothing else.** Questions, plans, browser tools, tools TermOS does not
  know, and the auto and bypass modes are only shown: press [Go]. Codex does
  not say when it would not have asked (because you allowed the same for the
  session): such a call waits up to a minute too, if you are elsewhere.

`[agents] answer-from-center = false` (Settings → Developer → Allow and Deny)
turns this off for Claude Code and Codex: their questions are only shown.

**Only a person answers.** No command, no tool of an agent, no plugin and
nothing that comes through TermOS's control socket can. This is a rule, not a
wall: a program that runs as you, outside a sandbox, can do whatever you can.
It can start a second `termos` in a pane, for example, and press keys there. So
think before you let an agent open panes and type into them without asking.

**Claude Code's sessions in the background** (`claude agents`) are looked up
when the window opens and when you press `r`, not in between: the line below
the list says as of when. [Go] opens one in a window of its own, [Stop] ends
it. TermOS asks only a Claude Code it has installed itself (2.1.145 or later),
once for each account. When such a session asks for a permission, it can be
answered here as well; as it has no pane, a message tells you.

## System

- **Processes**, busiest first. Select one with a click or `↑` `↓`, then
  **[End]** (`e`). TermOS asks first, then asks the process to stop
  (SIGTERM; on Windows it is terminated). TermOS itself is never ended.
- **Sessions and panes** of the whole server: **[Go]** brings a pane to
  the front (going to its workspace or session, and minimizing the command
  center where it hides the pane), **[Close]** closes it after asking.
- **The machine:** disks, network (**[Network]** opens the network
  window), the TermOS version (**[Updates]**), **[Monitor]** for the system
  monitor.
- **Log:** the last lines of TermOS's newest log; **[Open]** opens it in
  your editor.

## History

Pick a range: **[1 h]**, **[24 h]** or **[7 days]** (or `[` and `]`):

- CPU and memory over the range (a picture on terminals that show images,
  braille dots elsewhere);
- tokens over the range, total cost and sessions;
- usage by model and tool calls by decision;
- what was done from the command center (processes ended, panes closed,
  agents answered).

## The history on disk

TermOS keeps the history in `~/.local/state/termos/center/` (Windows:
`%LOCALAPPDATA%\termos\center`), one file per day, readable only by you:

- agent turns' tokens and cost, by provider, model and session;
- each tool call's tool name and decision;
- sessions starting and ending;
- what was done from the command center;
- every minute, CPU, memory and network use, also while the command center
  is closed (one short wakeup a minute).

It never holds what you or an agent typed, a tool's arguments, or a
secret.

```toml
[center]
keep-days = 7      # 1 to 365
sample = "1m"      # "1m", "5m", or "off" to not record the machine
cli-usage = true   # the agent CLIs' logs: their tokens here, titles in agent.days
```

All three are in Settings too, under Command center. Claude Code's and
Codex's numbers are read from their own logs each time, not copied into
this history.
