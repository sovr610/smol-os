# Repositories you trust

A repository can bring commands of its own that run as you: hooks and MCP
servers for Claude Code, setup commands and tasks for TermOS. TermOS asks
once before it lets any of them run.

## What is asked about

| File | What it can run |
| --- | --- |
| `.claude/settings.json` (and `settings.local.json` when git tracks it) | hooks, variables, helper commands such as `apiKeyHelper` |
| `.claude/skills`, `commands`, `agents` | hooks and MCP servers they declare |
| `.mcp.json` | MCP servers |
| `termos.toml` | `[worktree] setup` and `servers`, and `[tasks]`, which agents may run unattended |

A repository with none of these is never asked about.

The question comes the first time something would run them: a plan or
best-of-N in the [harness](harness.md), or `termos worktree new`. It lists
everything it found:

```
proj brings things that run as you:
  .claude/settings.json  hook SessionStart: ./start.sh
  termos.toml  task test, which agents may run: sh check.sh
Programs they start in turn are not listed. TermOS asks again when these change.
Trust it? [y/N]
```

- **Yes:** agents work there as they do when you start them yourself.
- **No:** they work without the repository's own commands. Claude Code runs
  with your settings only, and gets the project's `CLAUDE.md` as text. A
  worktree's setup and servers are not run, and `termos task` commands from
  `termos.toml` are not allowed for agents.

## When TermOS asks again

The answer is for what was listed, and for the scripts in the repository
that hooks, MCP servers and setup commands name. When any of that changes,
after a pull or an agent's edit, it is a new question.

While a plan runs nobody is there to ask. Each task checks the folder it
starts in: when an earlier task added a hook, the next one runs without the
repository's commands, and its log says so.

A repository and its worktrees share one answer.

## Commands

```sh
termos trust            # what this repository would run, and your answer
termos trust --yes      # trust it   (--no: do not)
termos trust --forget   # ask again
termos trust --list     # every repository with an answer
```

In scripts there is nobody to ask, so `termos harness` and `termos worktree
new` go on without the repository's commands. `--trust` says yes.

The answers are in `~/.local/share/termos/trust.json`.

## What it does not cover

- **The project's code itself.** An agent that runs a project's tests runs
  its code, trusted or not. The [sandbox](agents.md#the-sandbox) is for that.
- **Claude Code, Codex and Gemini CLI in windows of their own.** They ask
  their own questions. Gemini CLI does only when its Trusted Folders
  feature is on, which it is not by default. TermOS never answers for you
  there, nor writes to their list of trusted folders.
- **An agent outside the sandbox with your permissions** can change
  anything you can, this file included.
