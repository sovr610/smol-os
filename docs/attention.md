# Agents that need you, command blocks, agents restored

With several agents at work, the one waiting for you should be easy to
find. TermOS marks it, takes you there with one key, and brings agents
back after a restart. It also tells commands apart in your shells, so
you (and agents) can jump between them, copy one command's output and
see which ones failed.

## An agent needs you

When Claude Code, Codex or Gemini CLI asks for permission or a question,
or a program sends a notification (OSC 9, 99 or 777, as `printf
'\e]9;Build done\a'` does):

- **its pane** gets a ring in the warn colour and a **● needs you**
  badge at its top right;
- **its tab** gets a **●**, and where the tabs do not all fit, `●2` at the
  right end of them counts those that need you out of sight (a click goes to
  the first);
- **a toast** says who and where (`claude in 1:api needs you: wants to
  use Bash`), and the **notification center** (prefix `N`) keeps it;
- **your terminal** shows a **system notification**, where it can:
  kitty, iTerm2, WezTerm, Ghostty, Warp, foot and rxvt. Elsewhere, and
  inside tmux, there is none. `[notifications] system = false` turns
  them off.

Answer it in its pane, or in the [command center](center.md#the-list-of-agents)
(`C-b C`), where all agents that ask are in one list. The marks go when you
type into the pane, or click in it while you are already there (if its program
reads the mouse). They also go when the agent moves on, or when you stop it
with Esc (as far as [Limits](#limits) says). An agent that ends without a
word, because it was killed for example, loses its question too: the end of
its command says so, or in a shell that marks no commands the next prompt.

**Only you answer.** While an agent waits for you, TermOS types nothing into
its pane that comes through its control socket: no text from another agent's
tools, from `tos` or `termos msg`, and no pasted clipboard. Who tries gets an
error that says why. Once you have begun to answer, that stays so until the
agent asks again, ends its turn or ends: your key may have been the first of
several. This is a rule of TermOS, not a wall: a program that
runs as you, outside a sandbox, can do whatever you can.

**A key you meant for something else answers nothing.** A program can bring
the pane of an agent that asks to the front while you type. Your keys and
clicks then do not get there until you have stopped for half a second, and a
message says so.
Where nothing is asked, no key is lost.

**TermOS's own agent and the harness** are marked the same way: an agent
window that asks to run a command or got no answer from its provider, a plan
that waits for you, a run that finished or failed. In the window you are in there is only the mark, no
toast.

**When Claude Code's turn stops with an error**, it is marked in the same way,
and the message says why: signed out, a billing problem, too many requests,
the service failed, and what Claude Code itself said. The list of agents calls
it `failed`.

When an agent **finishes a turn**, it is quieter: a **✓** on its tab
(unless you are looking at that workspace) and an entry in the
notification center. No toast, no system notification. A turn with a
subagent, a workflow or an MCP task still at work has not finished: that
work opens the next turn. Commands left running, such as a dev server, may
never end, so the turn counts as finished and the entry says "1 command
still runs".

While an agent **works**, its tab shows a **⋯**, and with room for it how far
it is, where the agent says so: `1:api⋯42%`. The sign stands still: a turning
one would keep your computer drawing for as long as an agent works. With
`[ui] icons = "ascii"` or `"none"` the signs are `?` (needs you), `X`
(failed), `+` (done) and `~` (works).

A **long command** that finishes out of sight gets a ✓ or a ✗ on its
tab too, and a toast; see [links.md](links.md#when-a-long-command-finishes).

**A pull request** that you have TermOS follow calls you too: when its checks
end, and when somebody comments ([pull-requests.md](pull-requests.md)).

**Prefix `j`** (`agent.waiting`, or the first item of ◆ Menu → AI agents
while one waits) goes to the agent that needs you most: one that asks, the
longest first, then one that failed, then one that finished and that you have
not looked at. That is the first agent of the [command center](center.md)'s
list. (One in the background has no pane to go to: when only such a one
waits, a message says so.) It goes to another workspace or session if need
be, brings back a minimized window, and minimizes a floating one that hides
the agent.

### How TermOS hears from the agents

The CLIs run a command at points of their work (their *hooks*). TermOS
adds `termos agent event` to each account's settings:

| CLI | File | Events |
| --- | --- | --- |
| Claude Code | `settings.json` in the account's folder (`~/.claude` for `default`) | a permission request, a question, the end of a turn, a turn you stopped, a prompt, the start and end of a conversation |
| Codex | `hooks.json` in its folder (`~/.codex`) | the same |
| Gemini CLI | `.gemini/settings.json` | the same, without a turn you stopped |

- **When:** installing a CLI with TermOS, adding an account and opening
  an agent window add them. `termos agent hooks` adds them to every
  account by hand; `termos agent hooks --remove` takes them out. When TermOS
  starts, it brings those of an earlier version up to date. Those of another
  TermOS on this machine it leaves alone then.
  `[agents.hooks] register = false` stops TermOS adding them.
- **Your own hooks** and other settings stay as they are.
- **They take a moment** when a prompt is sent and when the agent is done:
  TermOS keeps the project's files then, for [taking the turn back](undo.md).
  Mostly it is a few hundredths of a second, and never more than about two
  seconds: in a folder that takes longer it is not tried again for an hour.
  `[agents] undo = false` leaves it out.
- **A request for a permission** can wait for your answer in the
  [command center](center.md#the-list-of-agents). It is the only hook that
  prints something, and only your answer. It ends when you type into the
  agent's pane, when the agent goes on or ends, and after ten minutes at most
  (Codex: one). Without an answer the CLI asks as it always does.
- **If TermOS does not answer** within a second, the hook gives up: the agent
  goes on.
- **Codex** asks you whether to trust new or changed hooks: say yes, or
  Codex will not run them, and TermOS will not hear of its questions. This
  version of TermOS changed one and added one, so Codex asks once more. Your
  own hooks keep their place and your trust.
- **Codex's automatic reviewer:** what it decides needs nobody, so TermOS
  marks nothing. Which one decides, TermOS reads in Codex's own log of the
  conversation. Where that does not say, there is a mark, as before.
- **`claude -p`** asks nobody, so its requests mark nothing.
- **Claude Code's background sessions** are in no pane, so they mark none. The
  command center lists them.
- **An agent that an agent starts,** as `claude -p` in one of Claude Code's
  commands, does not take the place of the one you talk to. On Windows, and
  inside Codex, TermOS cannot tell them apart: there the newest counts.
- **Outside TermOS** the command does nothing. It always succeeds, and prints
  nothing but the answer you gave, so it can never stop or change the agent's
  work by itself.
- **`CLAUDE_CODE_EVEN_MORE_DANGEROUSLY_SKIP_PERMISSIONS`** has no effect in
  Claude Code while a hook hears of its permission requests, as TermOS's does.

### What programs say themselves

Coding agents can also say in the terminal itself what they are doing (the
Program Status Protocol, OSC 7501). TermOS tells them that it reads this.
Claude Code (from 2.1.295), Codex (from 0.163), OpenCode 2 and others then
report `working`, `blocked`, `done`, `error` or `idle`, some with a line of
text and how far they are. Gemini CLI does not yet. Antigravity CLI does
(from 1.4.0), and it is all that TermOS knows of it: TermOS adds no hooks there.

- **It works where hooks cannot reach:** for an agent on another machine over
  SSH, or in a container. There it is all that TermOS knows, and the marks,
  toasts and the list go by it. Not through a tmux on the way before its
  version 3.9.
- **With the hooks,** both count: a question or a failure is shown whichever
  of them tells it, once. That a turn is over the hooks say, also when the
  agent goes on reporting `working` because a command it started still runs.
- **It ends** when the program takes it back, with the next prompt of the
  shell, when the shell has the terminal again, or when the terminal is reset
  (`reset`). That something is done or failed stays until you have seen it.
- **Only a claim.** Any program can say anything. So you answer its question
  in its pane, TermOS shows the name it gives itself only where it knows no
  better, hides keys and passwords in its text, and calls you for one pane
  every three seconds at most. While it says that it waits for you, nothing
  that comes through the control socket is typed there. When it says that it
  goes on, but nobody was seen to answer what the hooks told of, that stays so
  until the hooks speak again.
- **Your scripts** can do the same: [`tos status`](tos.md#what-a-script-is-doing).

**The terminal around TermOS** is told how the agent stands that needs you
most, if it says that it reads this (kitty 0.50, iTerm2 3.7.5, Zellij 0.46
and others do, tmux from 3.9 on), so its own tab can show it: in the session
you have open, and in those no other terminal has open. It says which agent and
where, not what it asks. When you detach or quit, it is taken back; a TermOS
client that is killed cannot do that.

## Agents come back after a restore

When a session is restored (after a crash or a reboot; [sessions.md](sessions.md)),
an agent window comes back as the same CLI, in the same account and
folder, and continues its conversation:

- the conversation its hooks reported, when the CLI still has it;
- else that folder's latest conversation in that account;
- else a new one.

An agent you ran in a shell (`claude` typed at a prompt) is typed into
the restored shell again, so the shell is there when it exits.

`[session] restore-agents = false` brings back shells only.

## Command blocks

TermOS starts **bash, zsh, fish and PowerShell** with a small script.
The script loads your own configuration first (`~/.bashrc`, your
`ZDOTDIR`, your profile), then marks each prompt, command line, output
and exit status with the OSC 133 sequences that other terminals use
too. Your dotfiles are not changed. `[shell] integration = false` turns
it off:

```toml
[shell]
program = "/bin/zsh"    # optional: the shell (also `shell = "/bin/zsh"`)
integration = false
```

With the marks, TermOS knows each command's **block**: its prompt, its
command line, its output and its exit status.

- **Failed commands** show `✗ 2` (the status) at the right end of their
  line, where the line is blank.
- **Jump between prompts:** in copy mode (prefix `[`), `[` goes to the
  previous prompt and `]` to the next. `pane.prompt-prev` and
  `pane.prompt-next` in the palette start copy mode there.
- **Copy one command's output:** in copy mode, `o` copies the output of
  the command the cursor is in. Prefix `y` (`pane.copy-output`) copies
  the last command's.
- **Ask an agent about it:** prefix `e` (`pane.ask-agent`, or a
  right-click) puts the last command, how it ended and the end of its output
  into the prompt of the agent that works there: in the same workspace, or
  in the same project. Nothing is sent: add what you want and press Enter.
  What looks like a key or a password is masked. Where there is no agent,
  TermOS offers to start one with it as its first message (TermOS's own agent
  has it in its prompt). Into an agent's open question nothing is pasted:
  answer it, then press prefix `e` again. After `clear`, or with an output
  longer than the scrollback, the agent gets what is left. The output is
  marked as output, but look at it before you press Enter. For a command on
  another machine (over SSH) it says which one, and no folder of this machine.
  A program can print
  anything, also the marks that say where a command starts.
- **Agents read the last command:** `tos read --command` prints this
  pane's last command, its output and its exit status;
  `tos read 3 --command` does the same for pane 3. TermOS's MCP tool
  `read_pane` takes `last_command: true`. Keys and passwords in the
  output are masked, as for the rest of `read_pane`.

```
$ tos read --command
$ cargo test
   Compiling app v0.1.0
error[E0425]: cannot find value `x` in this scope
[exit status 101]
```

## Limits

- **bash before 4.4** (macOS's `/bin/bash` is 3.2) marks prompts but
  not where output starts, so its commands have no exit status. Use a
  newer bash (Homebrew's) or zsh.
- **cmd and `sh`** are not marked. A program can still print the marks
  itself (`printf '\e]133;A\a'`).
- **Prompts that redraw themselves** in unusual ways (some zsh plugins
  replace the line editor's start hook) may lose the mark between the
  prompt and the command line. The command line then comes from zsh
  itself, which reports it.
- **The block of a command still running** ends at the cursor. A
  full-screen program (an editor, `less`) is not part of its output.
- **A turn you stop with Esc** loses its mark only in a Claude Code that
  TermOS installed (2.1.335 or newer), and only when no other `claude` on
  your `PATH` shares its settings: an older one would show a warning at
  every start for a hook it does not know. Codex tells of it since 0.150
  at the latest. In Gemini CLI, other Claude Codes and older Codexes the
  mark stays until you type, and the list says "working" until the next
  message or the program's end. Where the agent
  [says itself](#what-programs-say-themselves) that it is idle, the list
  shows that in any case.
- **The click that brings you to a pane** does not count as an answer, even if
  it was one: the mark then stays until the agent itself, or its hooks, say
  that it goes on.
- **Claude Code's subagents** may show their question only when TermOS lets
  go of it: when you go to the pane.
- **On Windows,** a Claude Code that is killed leaves the hook of an open
  question running until its window closes, or for ten minutes at most. It is
  also not known whether the console that TermOS starts programs in lets what
  they [say themselves](#what-programs-say-themselves) through.
- **A program on another machine that is killed** while it waits for you
  stays marked until that shell shows a prompt that it marks (OSC 133), or
  the connection ends. `printf '\033]7501;state=clear\033\\'` typed there takes
  it away.
- **A program that only sends a notification** (OSC 9, 99, 777) and has no
  hooks of TermOS is marked, but TermOS cannot tell whether it asks
  something: text from the control socket still gets there.
- **System notifications** need a terminal that shows them (above).
  TermOS cannot tell what the terminal around tmux is.
- **An agent restored in a shell** is typed into it with `tos`, which
  must be on the shell's `PATH`. TermOS puts it there for its panes, but
  a shell configuration that replaces `PATH` can drop it.
