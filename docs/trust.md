# Repositories you trust

A repository can bring commands of its own that run as you: hooks and MCP
servers for Claude Code; setup commands, tasks, layouts and saved commands for
TermOS. TermOS asks once before it lets any of them run. (Not about a task you
start yourself: see [the end](#what-it-does-not-cover).)

## What is asked about

| File | What it can run |
| --- | --- |
| `.claude/settings.json` and `settings.local.json` | hooks, variables, helper commands such as `apiKeyHelper`. In a worktree also the main checkout's `settings.local.json`, which Claude Code reads there |
| `.claude/skills`, `commands`, `agents`, also in folders below | hooks and MCP servers they declare |
| `.mcp.json` | MCP servers, and the commands that make their headers |
| `termos.toml` | `[worktree] setup` and `servers`, and `[tasks]`, which agents may run unattended |
| `termos.toml` | `[layout.NAME]`: its panes' commands, and `[[snippets]]`: the command ([layouts.md](layouts.md)). Asked when you open one, not before |

A repository with none of these is never asked about. Neither are your own
permission rules in `settings.local.json` (when git does not track it); its
hooks are, because an agent can write that file too. What TermOS cannot read
or understand is listed as such.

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

A long command is cut, and says by how much. `termos trust --all` shows the
whole list when it is long.

- **Yes:** agents work there as they do when you start them yourself.
- **No:** they work without the repository's own commands. Claude Code runs
  with your settings only. A
  worktree's setup and servers are not run, and `termos task` commands from
  `termos.toml` are not allowed for agents.

## Rules and skills for agents

An `AGENTS.md` or `CLAUDE.md` and the skills in `.agents/skills` run nothing: they are
text that tells agents how to work here
([agents.md](agents.md#the-projects-rules-and-skills)). They can still give bad
advice, so TermOS asks about them, too, by themselves and once:

```
This project has rules for agents: AGENTS.md (3.1 KiB).
They tell agents how to work here. What an agent may do stays the same. TermOS does not ask again when they change.
Use them? [y/N]
```

- **When:** when you open an agent window there, before the first plan of the
  harness, and with `termos trust`. Not where you trust the repository's commands: then
  its rules count.
- **Who gets them from TermOS:** its own agent, in windows, with `termos agent ask` and
  in the harness; and Claude Code in the harness where the repository is not
  trusted, as it does not read them there itself.
- **Not asked yet**, as in a script: TermOS's agent works without them and says so.
  Claude Code gets the rules as text; only a no keeps them from it.
- **Who reads them without TermOS:** Codex CLI its `AGENTS.md`, and Claude Code its
  files where the repository is trusted or runs nothing. A no here does not
  change that.
- **An edited file** is no new question, unlike a changed command: rules change
  often, and what an agent does because of them is still asked about.

## When TermOS asks again

The answer is kept for each thing by itself, with the scripts in the
repository that a hook, an MCP server, a setup command or a layout names. When one of
them changes, after a pull or an agent's edit, TermOS asks about that one.
Until you answer, none of the repository's commands run.

While a plan runs nobody is there to ask. Each task checks the folder it
starts in: when an earlier task added a hook, the next one runs without the
repository's commands, and its log says so.

A script that git ignores changes nothing about an answer where it is missing,
or where the project's own setup made it: `.venv/bin/pytest` is the same
command in a worktree without a virtual environment. One that an agent wrote or
changed does. (Answers given before this version do not know the difference;
`termos trust --yes` renews them.)

A repository and its worktrees share one answer.

**Layouts and saved commands** in a `termos.toml` run only when you open one
by name, so the question comes then, in a window that shows every command. After
a yes the layout opens; after a no your own layout of the same name opens, if
you have one. The palette and `termos layout list` say which ones are the
project's. Changing a file that a command only shows you, opens in an editor or
writes (`tail -f dev.log`, `nvim README.md`, `npm run dev | tee dev.log`) is no new
question.

**Which `termos.toml`:** the one in the folder and those above it, up to the top
of its git repository. Outside a repository, up to the first folder of another
owner. A file counts when it is yours, root's or of whoever owns the folder it is
in, so nothing that someone else puts into `/tmp` does. One larger than 1 MiB, or a
link that leads out of the repository, is not used at all (`termos trust` lists it).

## Commands

```sh
termos trust            # what this repository would run, and your answer
termos trust --all      # the same, however long the list
termos trust --yes      # trust it   (--no: do not)
termos trust --forget   # ask again
termos trust --list     # every repository with an answer ("changed": asked again)
termos trust --open layout:dev     # only this layout (or snippet:NAME); --yes, --no
```

**Language servers** in Claude Code windows
([languages.md](languages.md#language-servers-for-claude-code)) have an answer
of their own, since they run a project's build scripts even where a repository
brings nothing else. Once you have given it, `termos trust` shows it, and
`--yes`, `--no` and `--forget` change it with the rest.

**Rules and skills for agents** ([above](#rules-and-skills-for-agents)) have one
as well. `termos trust` shows it, or asks; `--yes`, `--no` and `--forget` change it
with the rest. To trust the rules and not the commands, or the other way round,
answer the two questions of `termos trust` (after `--forget`).

**Checks without a sandbox** ([checks.md](checks.md#without-a-sandbox)) have one
too, on a system where TermOS has no sandbox for them. It is about running the
project's code as you, not about its commands: trusting those, also with
`--yes`, is no yes to this. A `bwrap` that lies in a project is no sandbox:
TermOS passes it over. `--no` and `--forget` take a yes back; after
`--forget`, `termos check` and the harness ask again.

In scripts there is nobody to ask, so `termos harness` and `termos worktree
new` go on without the repository's commands. `--trust` says yes, for the harness
also to its rules for agents, unless you have said no to those.

The answers are in `~/.local/share/termos/trust.json`.

## What it does not cover

- **A task you start yourself:** `termos task test`, or "Test this project" in
  the menu, runs what the repository says, as `make test` would.
- **The project's code itself.** An agent that runs a project's tests runs
  its code, trusted or not. The [sandbox](agents.md#the-sandbox) is for that.
- **Claude Code, Codex, Gemini CLI and Antigravity CLI in windows of their
  own.** They ask their own questions. Gemini CLI's come from its Trusted Folders
  feature, which is on by default: in a folder you do not trust it leaves out the project's
  settings, rules and skills. TermOS never answers for you
  there, nor writes to their list of trusted folders.
- **An agent outside the sandbox with your permissions** can change
  anything you can, this file included.
