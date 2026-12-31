# The harness: one coding tool over Claude Code, Codex and API models

Give the harness a goal ("add retries to the HTTP client"). A planning model
splits it into tasks: searching, coding, tests, review and so on. Each task
goes to the backend and model that suit it:

- Claude Code or Codex CLI, headless, under your subscriptions first;
- an API model through TermOS's own agent, when your settings say so or
  when a CLI can't take the task.

You see the plan and change it if you like. Then it runs. In a git
repository, tasks that change files run at the same time, each in a worktree
of its own, and the result lands on a branch for you to review
([worktrees.md](worktrees.md)). Elsewhere they run one at a time in your
folder. Every hand-off is shown and recorded.

The harness also runs **best-of-N**: one prompt on several backends at once,
each attempt in a worktree, compared side by side, one kept
([below](#best-of-n)).

## Opening it

- ◆ Menu → AI agents → **Harness: plan a goal**, or `harness.open` in the
  palette (`harness.open add a --verbose flag` plans that goal).
- `tos harness` in a pane opens it for that pane's folder;
  `tos harness add a --verbose flag` plans the goal at once.
- From any terminal: `termos harness run "add a --verbose flag"` plans,
  shows the plan, asks, and runs it there (see [Commands](#commands)).

The project is the folder of the pane you open it from.

## The window

```
 Goal › add retries to the client                                     [Plan ⏎]
 Plan: Retry failed requests · 3 tasks — change them if you like, then Run (r)
──────────────────────────────────────────────────────────────────────────────
 ✓ t1  search      Find the HTTP calls  │ t2 · coding · Add retries
 ◐ t2  coding      Add retries          │ after t1 · changes files
 ○ t3  review      Review the change    │
                                        │ Running on
                                        │ Codex CLI (its default model)
                                        │ ✗ Claude Code: usage limit reached
                                        │
                                        │ Prompt
                                        │ Retry failed requests three times…
 [Stop task s] [Stop all S]                                Tab: goal · q: close
```

- **Goal line:** type the goal and press Enter. `Tab` moves between the
  goal and the tasks.
- **Tasks:** `↑` `↓` select one. The right side shows where it goes and
  why, its prompt, what it did (files read and changed, commands run) and
  its answer. `PgUp` `PgDn` or the wheel scroll it.
- **While the plan waits:**
  - `r` runs it;
  - `w` [keeps it for later](#plans-that-wait-and-go-on);
  - `e` edits the selected task's prompt;
  - `t` changes its kind;
  - `b` picks its backend by hand (once per backend, then back to automatic);
  - `d` drops it;
  - `K` and `J` move it up and down (as long as it stays after the tasks
    it needs);
  - `n` starts over.
- **While it runs:** `m` [tells the selected task's agent something](#talking-with-an-agent-while-it-works),
  `a` leads to its question when it asks one, `s` stops the task, `S` stops
  everything. The CLIs and the programs they started are stopped.
- **When it is done:** `R` opens the result in the review window (the plan's
  worktree, or the selected attempt of a best-of-N), `c` copies the
  selected task's answer, `n` starts a new plan. In a best-of-N, Enter keeps
  the selected attempt.

Every key has a button at the bottom.

What concerns the plan as a whole stands above the selected task's details: a
setup that failed, why nothing was checked. A finished plan says **unchecked**
beside "Done" when TermOS ran no check on its work, and **no check ran on the
result** when you stopped it before the last ones.

## How a plan runs

**Kinds and tiers.** Each task has a kind, and each kind has a tier: how
strong (and how costly) a model it gets. These are the defaults, drawn from
the research in [model-guide.md](model-guide.md):

| Kind | What it is for | Tier |
| --- | --- | --- |
| `planning` | deciding the approach for a hard problem | frontier |
| `coding` | writing or changing code | balanced |
| `review` | looking for bugs and risks in changes | frontier |
| `tests` | writing or fixing tests, and running them | balanced |
| `search` | finding where things are and how they work | fast |
| `small-edits` | a rename, a value, a one-line fix | fast |
| `docs` | documentation and comments | fast |

**Which backend.** The backends are tried in order: Claude Code, then
Codex CLI, then each API backend. Subscriptions come first because they
cost nothing per token. Each backend fills the tier with the model you set
for it. Without one, a CLI uses its own default model, and an API backend
uses its nearest tier that has a model.

A backend is passed over when:

- it is not installed;
- it has no model for any tier;
- the plan's API budget is spent;
- `claude-sandbox = "required"` is set, the task changes files, and Claude
  Code's sandbox cannot be used here;
- `claude-box = "required"` is set, and [TermOS's sandbox](#termoss-sandbox-around-claude-code)
  cannot go around Claude Code;
- its plan's limit was reached earlier in this run.

**Fallback.** When a task fails on a backend, it goes to the next one. When
Claude Code or Codex reaches its plan's usage limit, it is not used again in
the plan until that resets. When nobody else can take the task, the plan
[waits for the reset](#at-a-plans-limit). The harness never moves to another account of the same CLI by
itself: switching accounts to get around a limit is your choice
([accounts.md](accounts.md)). Use `[harness] fallback = false` to stop at
the first failure.

**Reviews by someone else.** A review goes first to a backend other than
the one that wrote the code it reviews: Codex reviews Claude Code's work,
and the other way round. Models tend to favour their own output. The
evidence for this is general research on models judging their own work,
not a study of code review ([model-guide.md](model-guide.md#4-recommended-task-type--tier-defaults)).
Set `[harness] cross-review = false` to turn it off.

**Order.** A task starts when the tasks it depends on are done, up to
`[harness] parallel` at once. A task whose dependency failed is not run.
Where tasks that change files (coding, tests, small edits, docs) work
depends on the project:

- **In a git repository** they run at the same time, each in a worktree of
  its own ([Worktrees](#worktrees)).
- **Elsewhere**, or with `[harness] worktrees = false`, they work in your
  project folder one at a time, each after every earlier one. Read-only
  tasks (planning, review, search) run alongside.

**What a task is told.** Its prompt, which plan it belongs to, the project
folder, and the answers of the tasks it builds on. Agents end with a short
summary of what they did, which the next tasks see.

## Worktrees

In a git repository, a plan gets a worktree and a branch of its own,
`termos/plan-<id>`, made from the branch your project is on
([worktrees.md](worktrees.md)).

- **Each task that changes files** works in a worktree of its own, made
  from the plan's branch as it is when the task starts, so it sees the
  changes of the tasks it depends on. When it finishes, its changes are
  committed there (as `<task>: <title>`) and merged into the plan's branch,
  one merge at a time. Its worktree then goes.
- **Before it is merged** the project's checks run on it ([below](#checks)).
- **Read-only tasks** look at the plan's worktree, with everything merged
  so far.
- **A conflict.** When a task's changes conflict with what other tasks merged
  meanwhile, the task runs again on top of the plan's branch as it is now,
  told which files conflicted. If that conflicts too, the plan stops: no
  new task starts, and you decide in the plan's worktree.
- **The result** is the plan's branch, in its worktree. The window's
  **[Review the result]** (`R`) opens it in the review window, where you
  can answer, merge it, open a pull request, or discard it. `termos harness
  run` prints where it is.

**Setup.** When the project's `termos.toml` has a `[worktree] setup` (such as
`npm ci`) and you trust it, it runs once, in the plan's worktree, before any
task starts. It does not run again: by then it could run what an agent wrote. A
task that adds a package fails the checks that need it, and is marked.

- It runs whenever a task of the plan changes files, also when the project has
  no checks. `S` stops it, and the plan with it. Each command may take
  `check-minutes`.
- **The tasks' worktrees get a copy** of the files it made that git ignores
  (`node_modules`, `.venv`), but not of what you put there later. Paths to the
  plan's worktree become paths to the task's in virtual environments and their
  programs, in links, and in single files such as a `config.mk` that
  `./configure` wrote. So a project installed with `pip install -e .` is the
  task's own. Build folders of CMake are not copied, as CMake refuses them in
  another place.
- **Another file may still name the plan's worktree,** one inside a build folder
  for example. In the sandbox that worktree cannot be seen, so a check that
  needs it fails, before the task too. Without a sandbox it would test the code
  there: let your setup write relative paths.
- **What git does not ignore is taken back:** a lock file that `npm install`
  writes anew, for example. The run names these files; commit them yourself if
  they belong to the project.
- When it fails, or you do not trust the project, the plan goes on without it and
  says so.
- On Windows the small programs in a virtual environment's `Scripts` (such as
  `pytest.exe`) are left out of the copies, as they would start the plan's
  Python: write `python -m pytest` in your tasks. Links to folders are left out
  where Windows does not let you make them (developer mode does).

Your project folder is not touched. Changes you have not committed there
are not in the plan's worktree: the window notes this when it happens.

## Checks

An agent's "all tests pass" is a claim. In a git repository TermOS runs the
project's own checks after each task that changes files, before the task is
merged ([checks.md](checks.md) says which they are and how they run).

- **What fails goes back to the agent that did the work,** in the same
  conversation, with the output. The checks run at most three times on a task
  (`check-rounds`), so it gets two chances to repair it. When the conversation of
  an API task is too long for the model by then, a new one gets the whole task.
- **Then the task is merged all the same, and marked:** `!` in the list, with
  what fails, and in the plan's review. The plan goes on. Nothing reaches your
  branch before you merge it. The same goes for an agent that cannot go on: its
  plan's limit is reached, or the API budget is spent.
- **Nobody gets the blame for what was broken before.** A check that fails is
  run on the code the task started from as well. When it failed there too, the
  task is merged without a mark. When more tests fail than before, only those
  go back. Later tasks are told what is broken already.
- **At the end** every check runs once on the whole result, since two tasks
  that pass can fail together. They run in a worktree of their own, made from
  the plan's branch, so a file that git ignores and only one task had does not
  help. What fails here is not sent back to anyone: `R` opens the review, and
  `f` there gives it to an agent. When you stop these checks, the marks of the
  tasks stay.
- **You can work in the plan's worktree meanwhile.** The review then says that
  the checks were for other code. Commit a file you have changed there before
  the next task ends: TermOS does not merge into changes that are not committed.
- **A project with a `check` task** gets that and lint after each task, and the
  full tests only at the end. Use this when your tests are slow.
- **A task that changed the checks themselves** (a `Makefile`, the scripts in
  `package.json`) says so beside the result.
- **A check that passed before the task and gives no result now** counts as
  failed: its tests are gone or hang, or it needs the network or a tool that is
  not there.

When a check could not run before the task either, for lack of the network or a
tool, it counts as neither: the task is merged and the log says why.

**Where there is no sandbox,** the run asks before the first task that changes
files, once for each project: checks, and the project's commands that agents
run, would run as you, with code an agent has just written. It asks only for
what has no sandbox and would run in this plan. Where they would run in
[TermOS's sandbox around Claude Code](#termoss-sandbox-around-claude-code) for now, it
says that too. But there is one answer for a project: a yes also holds when that sandbox
is not there any more, and for `termos check`. Without your yes:

- the project's checks do not run, and the work is merged unchecked;
- the project's commands are left out for an agent that has no sandbox of its
  own. TermOS still checks the work where its own sandbox works.

`termos trust --forget` makes TermOS ask again. In a terminal, Ctrl-C at the
question ends the command.

**A review's findings** go back to the agent whose work it is, once. It fixes
those it thinks are right and says why not for the others; the checks run
again. The findings of several reviews go back one after another. A review never
approves a merge. TermOS goes by the review's last line, `Findings: N`; without
one nothing goes back, and the log says so.

Without git, or with `worktrees = false`, nothing is checked: run `termos
check` yourself.

## Best of N

One prompt to several backends at once, to pick the best answer:

- `harness.best claude:2,codex:1 add retries to the client` in the palette;
- `termos harness best --with claude:2,codex:1 "add retries to the client"`
  in a terminal.

`claude:2,codex:1` means two attempts on Claude Code and one on Codex
(`claude,codex` is one each; at most 8). Names are the harness's backends:
`claude`, `codex`, and each API backend. It needs a git repository.

- **Each attempt** works in a worktree of its own (with its own ports), from
  the branch your project is on, as a coding task on that backend.
- **When it finishes**, its changes are committed there and your project's
  tests run on them, in the sandbox and without the internet. Where there is no
  sandbox they run only after a yes from you ([checks.md](checks.md)).
- **The window** lists the attempts side by side: lines changed, tests
  passed, failed or not found, time and tokens. Each one's details show the
  last 200 lines of its tests; agents can read all of it
  ([agents.md](agents.md#whole-outputs)). `R` opens an attempt in the review window.
- **Keep one** with Enter: the other attempts' worktrees are discarded. The
  one kept stays a worktree to merge or open as a pull request.

From a terminal, `termos harness best` lists the attempts with their
worktrees; keep one with `termos worktree merge NAME` (or `pr`) and
discard the others with `termos worktree discard NAME --yes`.

## Talking with an agent while it works

You see an agent go the wrong way, or forgot to say something: tell it, without
stopping the task. Select the task, press `m`, write, press Enter. (What you paste
keeps its lines; they show as `⏎`.)

The agent reads it as soon as the tool that it uses at that moment is done, and goes
on in the same piece of work. The task's details show under "You told it" whether it
has **read** it. When its answer comes first, it reads your message after it and
works on. A message that no agent has read goes to the next one that gets the task,
and that one also learns what you told the first.

This works with Claude Code from 2.1.214 and Codex from 0.148.0. With an older one, with
an API model, and while the task's checks run, `m` says that it does not. `[harness]
talk = false` switches it off: then each agent gets its task and is on its own.

### When an agent asks

An agent that wants to do more than [it may](#what-the-agents-may-do) asks you: Claude
Code before a command that is not on the list, a page on the web or a change outside
the project, Codex before a command or a change outside of its sandbox. The task shows
`?` and "asks you", the harness window gets the mark of a window that needs you, and
the question stands in the [command center](center.md) (`C-b C`, or `a` in the
harness window). There you say **Allow** or **Deny**, to this one thing, this once.

- **Read what stands below the command.** "runs outside of Codex's sandbox" and "no
  sandbox is around it" mean: as you, with your files and your network. "it reaches only
  addresses in claude-hosts" means that a download from elsewhere fails in spite of your
  yes.
- **15 minutes,** then it is refused and the agent goes on without it. `[harness]
  ask-minutes` changes that; with 0 it is refused at once. The waiting does not count for
  `task-minutes`, and other tasks go on.
- **After one that nobody answered** the task asks no more: an agent that is refused
  tries the next way, and each would wait as long. It asks again when you tell it
  something.
- **Only you can say yes,** by a key or a click in the command center. No command, plugin
  or agent can.
- **Read-only tasks** of Claude Code can ask to read a page on the web; those of Codex ask
  nothing.
- **For a file** it says what happens to it: create, DELETE, change or move.
- **What cannot be shown whole** is refused without a question. That is also so when Codex
  asks for the network, as it does not say for which command.
- `termos harness run` in a terminal has no command center: there nothing is asked, and
  the rest is refused as before.

### When a task moves on

When an agent fails or reaches its limit, the next one is told in short who began, why
they stopped, which files in its folder are changed and not committed, what it did last,
and what you had told it. Secrets are masked in it, as this can go to another provider.

### What it rests on

Codex runs as `codex app-server` for this, Claude Code with `--input-format stream-json`
and `--permission-prompt-tool`. When a version does not speak them, the task runs as
before (`codex exec`, `claude -p`), and its log says so. TermOS does not name the folder
to Codex, because Codex would then write down that you trust the project; and it uses
Codex so only when Codex confirms that you decide, not a model of its own.

## Plans that wait and go on

A plan that you approved is kept in TermOS's state folder with all it has done. It does
not need its window: close that, and the plan goes on. **Plans** (◆ Menu → AI agents, or
`plans.open`) shows all of them: what runs, what waits and for what, what was cut off and
what is done. When a plan without a window needs you or is done, a notification says so.

### Later

`w` on a plan that waits for your approval keeps it for later, instead of `r`. Write when:

| | |
| --- | --- |
| nothing | when it is its turn: as soon as no other plan is at work |
| `22:30`, `tomorrow 9:00`, `mon 9:00`, `2027-01-04 09:00` | not before that time |
| `in 2h`, `in 90 min` | so much later |
| `after PLAN` | when that plan is done, and on top of its result (its id: `termos harness plans`) |

One plan runs at a time, as they share the same limits. What the run would ask you (may
the project's commands run without a sandbox?) is asked now, as you may be asleep then. A
plan that waits for another starts only if that one finished all of its tasks; else it is
held, and the list says why.

In the list: `K` and `J` move a plan, `h` holds it back, `g` starts it at once, `d` drops
it (twice). **TermOS has to run** when the time comes; it does not start your computer or
itself. A plan that cannot start just now (its folder is not there, the settings have a
mistake) says so and is tried again every ten minutes.

### At a plan's limit

When Claude Code or Codex reaches your plan's usage limit and no other backend can take
the task, the plan stops where it is and says until when: both name the time at which the
limit resets. Then it goes on by itself, on the same account, in the same conversation and
the same worktree. When the reset is more than 24 hours away (a weekly limit), when the
CLI did not say when it is, or when it waited three times and got no further, it asks you
instead. `[harness] wait-for-limits = false` lets the task fail, as it was before.

### After a restart

- A plan that **only waited**, for its turn, a time or a limit, goes on by itself when
  TermOS starts again.
- A plan that was **cut off in its work** asks first. What was done stays; the task that
  was at work goes on in its conversation and its worktree. An agent that is still at work
  from before, because TermOS was killed, is ended first.

Stopping a plan that waits (`S`) puts the work of its unfinished tasks by; the plan's notes
say how to bring it back. A worktree with something that TermOS cannot commit, such as
credentials or a repository inside, stays where it is.

A best-of-N is not kept. Keys and passwords in goals, prompts and answers are masked in the
file, so a prompt that has one goes on without it: name the variable instead. Finished
plans stay in the list for 30 days, the last 50 of them; their results stay where they
are.

## What the agents may do

(What is protected on your system, in a minute: [sandbox.md](sandbox.md).)

Before the first plan in a repository that brings hooks, MCP servers or
tasks of its own, TermOS asks whether they may run
([trust.md](trust.md)).

Then it asks about the project's rules for agents (`AGENTS.md`, `CLAUDE.md`) and
its skills, when a backend would get them from TermOS: an API backend, or Claude Code
where you do not trust the repository
([trust.md](trust.md#rules-and-skills-for-agents)). Both questions come once.

Each backend gets a fixed set of permissions, so that a plan can work alone:

| Backend | Tasks that change files | Read-only tasks |
| --- | --- | --- |
| Claude Code (`claude -p`) | `--permission-mode acceptEdits`, and `--allowedTools` for the allowed commands, in [its own sandbox](#claude-codes-sandbox) | editing, shell and MCP tools taken away (`--disallowedTools`) |
| Codex CLI (`codex exec`) | its `workspace-write` sandbox: the project writable, no network | its `read-only` sandbox |
| API (TermOS's agent) | read and change files in the project; run only the allowed commands, in TermOS's sandbox | read, list and search files |

On Linux, all of Claude Code also runs in
[TermOS's own sandbox](#termoss-sandbox-around-claude-code), for both kinds of task.

For anything else Claude Code and Codex [ask you](#when-an-agent-asks). Without an
answer it is refused and shown in the task's log ("not allowed: …").

The allowed commands are the project's own build, test, lint, check and
format tasks (`termos task`, [languages.md](languages.md#build-run-and-test)),
plus any in `[harness] allow-commands`.

- **Words may be added** only after commands that take arguments, such as
  `cargo test`, `go test` and `pytest`. All others are allowed exactly as they
  are: `make test` does not allow `make test deploy`, nor `./gradlew test` the
  `publish` task.
- **TermOS's agent** runs them in its sandbox, and is refused dangerous
  commands and ones that need the network even when they match. Codex has its
  own sandbox, without network.
- **Claude Code** gets the list as its permission rules, and runs the commands
  in its own sandbox where there is one. Where there is none it runs them as
  you, so do not put `git push *` in `allow-commands`.
- **What you allow once** is not added to the list.
- This list keeps an agent to its task; it is no wall. An agent that may change
  files and run the tests can have the tests run any program. The sandbox is
  what holds that program.

### Claude Code's sandbox

Claude Code can run its commands in a sandbox. For tasks that change files,
the harness turns it on for that run, whatever the project's settings say:

- commands write only in the project folder and in `claude-writable`;
- they reach only the hosts in `claude-hosts`, so without any they have no
  network ([Claude Code itself](#what-it-reaches-on-the-network) also reaches what
  it needs);
- `.git` is read-only for them: TermOS makes the commits;
- they cannot read Claude Code's own sign-in, those of your other accounts, Codex
  and Gemini, nor `.claude.json`, where keys of MCP servers can be, nor
  variables that look like secrets (`GITHUB_TOKEN`, `AWS_*`), except those you
  name in `claude-env`.

It needs Claude Code 2.1.325 or newer. On Linux it also needs `bubblewrap` and
`socat`, and a system that lets programs make namespaces, also inside another
sandbox. **Ubuntu since 24.04 does not,** until you allow it:
[how](agents.md#on-ubuntu). On macOS there is
nothing to install; on Windows there is none. A project in a folder with `*`,
`?`, `[` or `]` in its name runs without it. `termos harness status` says
whether it can be used, and why not. A task's log says how its commands ran.

| `claude-sandbox` | The sandbox works | It does not |
| --- | --- | --- |
| `"auto"` | used | the project's own test, lint and build commands need your yes; those in `allow-commands` run |
| `"required"` | used | Claude Code gets no task that changes files; the next backend does |
| `"off"` | not used | as with `"auto"` |

- **Without your yes** the project's own commands are left out, and so are its
  Claude Code settings (hooks, servers and permission rules), even in a project
  you trust: a rule such as "always allow `npm test`" would let the command run
  all the same. A rule in your account's own settings still counts.
- **Your own Claude Code settings count too.** Commands in
  `sandbox.excludedCommands` run outside the sandbox, and the harness cannot
  change that. The task's log names them, and the project's own commands among
  them need your yes; with `"required"` they never run.
  `sandbox.filesystem.allowWrite` and permission rules of yours for other
  folders or hosts also open it.
- **`CLAUDE_CODE_SUBPROCESS_ENV_SCRUB`** makes the sandbox hold nothing. The
  harness does not pass it on; when your Claude Code settings or those of a
  project you trust set it, it is as if there were no sandbox.
- **Some files cannot be made by a command** in it, such as `.gitmodules` and
  `.claude/settings.json`. A task about them may fail.
- It holds commands only. What holds hooks, local MCP servers and plugins of
  yours is [TermOS's sandbox](#termoss-sandbox-around-claude-code), on Linux. Elsewhere they
  run as you.
- **When it fails for single commands** (`bwrap:` or `apply-seccomp:` in place of
  their output), these are not run, and the task's log counts them.
- When a run has to be killed, the sandbox can leave empty read-only files
  behind (`.bashrc`, `.mcp.json`). TermOS removes them from the task's
  worktree before it commits.

### TermOS's sandbox around Claude Code

Claude Code's own sandbox holds the commands it runs, but not its hooks, its MCP
servers and its file tools. Nobody watches a plan's tasks, so on Linux TermOS puts
all of Claude Code in a sandbox of its own (bubblewrap). Claude Code's goes on
inside.

- **It can write** in the project (a task that changes files) and in its account's
  folder, where it keeps its conversations and renews its sign-in. (We could not try
  the renewal in there. If Claude Code signs you out after a plan, set
  `claude-box = "off"` and tell us.) `/tmp` is a
  private one. `claude-writable` counts here too, except for the project in a
  task that only reads.
- **It cannot see** your keys (`~/.ssh`, `~/.aws` and
  [the others](agents.md#the-sandbox)), other accounts and other CLIs' sign-ins,
  what TermOS keeps about you, or the sockets of other programs: Docker, D-Bus,
  the ssh-agent, TermOS itself, and another Claude Code of yours.
- **Read-only in the account's folder:** settings (also those your company
  sends), `CLAUDE.md`, hooks, commands, agents, skills, plugins, output styles,
  rules, workflows, an old Claude Code in `local`, and scripts and texts (`.md`)
  beside them, such as the one for your status line. A second account also finds
  the scripts in `~/.claude` that the settings you share with it can name.
- **Empty at first in the account's folder:** what your other Claude Codes keep
  there while they work, such as the scripts they run before each command, their
  sessions in the background and the key to your editor. Each run has folders of
  its own for these.
- **Some calls to the system's kernel are refused** to all that runs in it: `perf`
  does not work, for example, and nothing types into your terminal
  ([the list](agents.md#the-sandbox)). Namespaces and mounts stay allowed, as
  Claude Code's own sandbox needs them.
- **`.claude.json` is a copy** for each run, which goes when the run ends. So
  what a run changes there, such as a new MCP server, is not kept. When you use
  the same account at the same time, a run can come to see the real file instead
  (that of the default account read-only).
- **Variables that look like secrets** are left out, but for Claude Code's own.
  The task's log names them.
- **TermOS's MCP server** is not there for Claude Code's tasks, in the sandbox or not:
  with it a task could run commands in a window, outside of every sandbox.
- **It reaches listed addresses only:** [see below](#what-it-reaches-on-the-network).

It needs Claude Code 2.1.348 or newer and bubblewrap 0.5 or newer, and on Ubuntu
24.04 [your leave](agents.md#on-ubuntu). TermOS tries it
before each run. `termos harness status` says whether it can be used, and each
task's log how it ran.

| `claude-box` | The sandbox works | It does not |
| --- | --- | --- |
| `"auto"` | used | Claude Code runs without it, with an open network, and the log says why |
| `"required"` | used | Claude Code gets no task at all; the next backend does |
| `"off"` | not used | not used |

**It is left out, and the log says so, when:**

- TermOS runs as root;
- Claude Code signs in at a cloud provider (Bedrock, Vertex AI, Foundry and the
  like), its settings get the key from a program (`apiKeyHelper`), or it reaches
  its model through a socket (`ANTHROPIC_UNIX_SOCKET`): what they need is hidden
  in it;
- the project has your whole home folder in it;
- Claude Code's own sandbox works, but not inside this one. Then that one is kept,
  as it also keeps the commands from the network and your sign-in;
- Claude Code did not begin in it. The task then starts once more without, and this
  Claude Code gets no such sandbox until TermOS starts again. A task that began is
  never run twice for this.

**It is not left out,** and the task fails and says why, when an agent can have brought
that about:

- the run was refused an address;
- the account's settings, hooks, servers or skills changed during an earlier run or in a
  [window in the sandbox](agents.md#in-the-sandbox): outside, that would count. Look at
  what the log names. `termos agent changed --ok` says that it is right. Until then Codex
  gets no task either when its own files changed so: nothing of TermOS's is around it;
- it, or the limit of its network, worked before since TermOS started, and now it cannot
  be made: for a full disk, say;
- each of five starts failed for a socket that had just gone, or more sockets are open
  than it can hide (2000).

**What hooks, servers and tools can miss in it:**

| Missing | What to do |
| --- | --- |
| Writing to `~/.npm` and `~/.cache`: servers started with `npx` or `uvx` may not start | name the folders in `claude-writable` (your commands may then write there too) |
| Variables with secrets, such as `GITHUB_TOKEN` | name them in `claude-env` (commands then get them too) |
| Folders elsewhere that links in the account's folder lead to, such as `projects` on another disk: its conversations are not saved there. The log names them | name the folders in `claude-writable` |
| What a hook saves in `CLAUDE_ENV_FILE` when a session starts, once TermOS sends a task back into the same conversation | let that hook run for `resume` too |
| An address that is not listed. The log names it | name the host in `claude-hosts` (your commands may then reach it too) |
| Plugins that write to their own folder (`plugins/data`), programs of Windows (WSL), `gh`, `aws`, `ssh`, Docker, D-Bus, the ssh-agent, a database's socket | `claude-box = "off"` |

The log also names the MCP servers that did not start.

**What it does not do:**

- **It does not look at what is sent.** What a hook or a server can read, it can
  send to every host that is allowed: the project, this account's sign-in, and most
  of your home folder, which stays readable because your tools live there. So: fewer
  places, not "nothing leaks".
- **What is read-only in a folder that is writable is no wall.** Claude Code's own
  sandbox needs a right (user namespaces) with which a hook or a server can move
  such a file aside and put another in its place. Its commands cannot. After each
  run TermOS looks: a worktree's `.git` file and the links of a second account are
  put back, and other changes to what is read-only there, or to the MCP servers in
  its `.claude.json`, are named in the log. With `worktrees = false` the project is
  your own checkout: when the log says that its `.git` is another one, look at it
  before you use git there.
- **It can change what Claude Code remembers** in that account: its notes and your
  earlier conversations, of other projects too.
- **What is hidden is looked up when a run starts.** A single hidden file that
  another program replaces later can be read from then on, by the commands too:
  `~/.npmrc`, or the default account's `~/.claude.json`, which any other Claude Code
  of yours saves as a new file while it works. A socket that is made later in a
  folder that is not hidden can be used, such as `/run/docker.sock` when you start
  Docker.
- **`"auto"` gives way** when the sandbox does not start, or Claude Code does not begin
  in it, also when a hook of yours or an earlier run is to blame for that. The limit on
  addresses goes with it. Only `"required"` never does.
- **On kernels before 6.12** some sockets without a file, such as an X server's, can
  still be reached.
- Codex has a sandbox of its own, and this one is not put around it.

### What it reaches on the network

In [TermOS's sandbox](#termoss-sandbox-around-claude-code), so on Linux only, Claude
Code and all that it starts reach these addresses and no others:

- **what Claude Code needs:** `api.anthropic.com`, `platform.claude.com` (it renews
  every sign-in there), `claude.ai` and `mcp-proxy.anthropic.com` (the connectors of
  your account);
- **what you allowed already:** the hosts in `claude-hosts`, the MCP servers that you
  added to Claude Code yourself, the gateway in `ANTHROPIC_BASE_URL`, and in your own
  Claude Code settings the pages it may read (`WebFetch(domain:…)`) and
  `sandbox.network.allowedDomains`. What a project says about any of these does not
  count.

Every other address is refused, and nobody looks its name up. The log of the task
names it, also when the task went well:

```text
refused: crates.io (4 times), example.org:8443. If a task needs them, add to claude-hosts under [harness]: "crates.io", "example.org:8443". Its commands may then go there too
```

| `claude-network` | |
| --- | --- |
| `"listed"` | as above |
| `"record"` | everything is reached, and the log names what no list has. Use it for a day, then copy the names |
| `"open"` | everything is reached, as before there was a limit |

- **Telemetry, update checks and `api.github.com`,** which Claude Code itself asks for
  at each start, are refused as well. The log names them once a plan, as a hook of
  yours (`gh`, for example) can need one of them.
- **Servers on this computer** (a model router, an MCP server) need their port:
  `claude-hosts = ["127.0.0.1:8080"]`. Ports below 1024 cannot be reached. MCP servers
  and gateways that you set up in Claude Code are there by themselves.
- **Your own network:** when a name that Claude Code needs leads there, it is refused,
  until you name it in `claude-hosts`. A name that leads to this computer, or to where
  clouds keep their machines' keys, is always refused.
- **Behind a company's proxy** TermOS goes on through the one that your environment
  or your account's Claude Code settings name. Its password does not get into the
  sandbox by variables; one that stands in Claude Code's `settings.json` can be read
  there. That proxy looks names up itself, so where they lead is for it to judge.
- **The network is not limited, and the log says so,** when that proxy is an
  `https://` or a SOCKS one, when a program signs in there (`proxyAuthHelper`), or when
  your company's settings for Claude Code name a proxy: they count more than TermOS's.
  With `claude-box = "required"` Claude Code then gets no task, unless
  `claude-network` is `"open"` or `"record"`.
- **Without TermOS's sandbox** there is no limit either: when it does not start under
  `"auto"`, and with `claude-box = "off"`.
- **On macOS and Windows** the network is not limited: TermOS can do that on Linux
  only. The log and `termos harness status` say so.

**What does not work in there:** ssh, databases, UDP and whatever else does not ask a
proxy; programs that take their proxy from settings of their own (git, npm, cargo); a
dev server seen from your browser, as its port is in the sandbox; signing in by a page
that comes back to `localhost` (do that outside).

**What it does not hold:** data sent to an allowed host, and another site behind the
same provider that is reached by the name of an allowed one.

Windows of agent CLIs can have such a limit too, and [ask you](agents.md#a-window-that-asks-before-a-new-address)
instead of refusing.

**When your account's files change during a run,** or while a window of Claude Code in
the sandbox is open, an agent can have done that. What
they then say of hosts, MCP servers, proxies and the sign-in does not count for later
runs, and the log says so. If it was you, name the hosts in `claude-hosts`; a proxy
can stand in the environment of TermOS.

## Settings

All of these are optional. `termos harness status` shows the result: each
backend, whether it can run, its models, where each kind of task goes, and
the allowed commands.

```toml
[harness]
order = ["claude", "codex", "anthropic"]   # backends in the order they are tried
planner = "claude"           # the backend that plans (default: the planning route's)
fallback = true              # try the next backend when one fails
wait-for-limits = true       # nobody else can take it: wait until the plan's limit resets
cross-review = true          # reviews go first to another backend than the author's
parallel = 3                 # tasks at the same time (editing ones only in worktrees)
worktrees = true             # in git: each edit in a worktree, the result on a branch
max-tasks = 8                # the most tasks a plan may have
task-minutes = 30            # a task running longer is stopped
talk = true                  # tell Claude Code and Codex something while they work, and let them ask
ask-minutes = 15             # how long a question waits for you, then it is refused (0: at once)
helpers = "ask"              # agents in windows hand tasks to each other: ask, allow or off (agents.md)
budget-usd = 2.0             # what API backends may spend on one plan (0: no limit)
auto-run = 0                 # plans of up to this many tasks start without asking
allow-commands = ["make check", "npm run lint *"]
allow-project-tasks = true
checks = true                # run the project's lint and tests on a task before it is merged
check-rounds = 3             # how often on one task; after the last it is merged and marked
check-minutes = 15           # checks running longer are stopped
claude-sandbox = "auto"      # Claude Code's sandbox for commands: auto, required or off
claude-hosts = ["registry.npmjs.org"]    # hosts it and its commands may reach (default: none)
claude-writable = ["~/.cache/sccache"]   # folders they may write to besides the project
claude-box = "auto"          # TermOS's sandbox around Claude Code (Linux): auto, required or off
claude-network = "listed"    # in there: listed (what it needs, and claude-hosts), record or open
claude-env = ["GITHUB_TOKEN"]            # variables with secrets it gets all the same (default: none)

# The model behind each tier, per backend. These are examples from
# docs/model-guide.md (November 2026); check what your plan and provider
# offer. An unset tier uses the CLI's own default model.
[harness.backends.claude]
account = "work"             # default: the account in use
models = { frontier = "opus", balanced = "sonnet", fast = "haiku" }

[harness.backends.codex]
models = { frontier = "gpt-6-astra", balanced = "gpt-6.1-sol", fast = "gpt-6-luna" }

# Every provider under [agents.providers] is an API backend of the same
# name; give it models to use it.
[harness.backends.anthropic]
models = { frontier = "claude-opus-5-5", balanced = "claude-sonnet-5-5", fast = "claude-haiku-5-5" }

# A second Codex account as a backend of its own. Once a plan reaches
# Codex's limit, no Codex backend is used again in that plan.
[harness.backends.codex-team]
kind = "codex"
account = "team"

# Which tier each kind gets, and optionally which backends to try.
[harness.routes]
coding = "frontier"
review = { tier = "frontier", backends = ["codex", "anthropic"] }
search = { tier = "fast", backends = ["anthropic"] }
```

- `disabled = true` on a backend keeps it out.
- `claude-hosts` takes the names of hosts, not URLs: `example.com`,
  `*.example.com` for all below it, or `example.com:8080` for one port only. Claude
  Code's own sandbox does not take `*.example.com` for `example.com` itself: name
  both. A test that an agent wrote can send what it can read to a host you allow.
- `claude-writable` takes whole paths (`/…` or `~/…`) of folders that exist;
  others are left out, and the task's log says so. Give it no folder that your
  shell or other programs load code from.
- `claude-env` takes the names of variables, not their values. A test that an agent
  wrote can read them.
- What stands above for `checks`, `check-…` and `claude-…` is the default, but for
  `claude-hosts`, `claude-writable` and `claude-env`: these are empty.
- A route's `backends` list replaces the order for that kind.
- A task you gave a backend in the window goes only there.

## Commands

```bash
termos harness status                      # backends, models, routes, allowed commands
termos harness plan "add a --verbose flag" # a plan, printed (nothing runs)
termos harness plan --json "…" > plan.json # the same, as JSON
termos harness run "add a --verbose flag"  # plan, show, ask, run
termos harness run --yes --plan plan.json  # run a plan as it is, without asking
termos harness best --with claude:2,codex "add retries"  # best-of-N
termos harness run --later="in 2h" "…"     # plan and ask now, run then (--later: in its turn)
termos harness plans                       # all plans and how they stand
termos harness go-on ID                    # go on with one that waits or was cut off
termos harness drop ID                     # forget one that nobody works on
```

`--project DIR` works on another folder. `termos harness run` prints each
hand-off and step as it happens, and each task's answer at the end. It
exits with an error when a task did not finish, or when the merged work fails
its checks. Ctrl-C stops the run; while it only waits for a limit, Ctrl-C leaves it
for later.

## What is recorded

- **The audit log.** Every hand-off goes into a hash-chained log in
  TermOS's audit folder (`termos audit show harness-<id>`; the id is shown
  at the end of a run): the goal, the plan, and for each task the backend,
  model and account it went to, what came of it, and why it moved on.
  `termos audit verify` checks it with the agents' logs.
- **The command center.** The journal gets the same hand-offs (names and
  outcomes only). The CLIs' own logs give their tokens, and TermOS's agent
  records its usage, so the command center counts each task once.
- **Saved sessions.** API tasks are saved conversations
  (`termos agent history`). A long one goes on with the agent's own summary of its
  older turns ([agents.md](agents.md#summaries)), and the task's log says so.

**Costs.** The window and `termos harness run` show the tokens used and the
dollars API backends spent, which counts toward `budget-usd`. Claude Code
reports an estimated cost even under a subscription. The harness shows it
as an estimate and doesn't count it, since your plan doesn't charge per
token.

## Limits

- **Secrets file:** if the API keys are in a passphrase-locked secrets
  file, `termos harness run` asks for the passphrase in the terminal. The
  window uses the server's secrets, unlocked once for every agent window.
- **Edits run one at a time outside git.** Parallel edits need a git
  repository (each in a worktree).
- **Task commits skip your hooks.** The commits the harness makes in its
  task worktrees use `--no-verify`; your hooks run when you commit, merge or
  open a pull request from the result. TermOS looks for credentials in them
  itself ([worktrees.md](worktrees.md#credentials)): when it finds one the
  plan stops.
- **Your git hooks do not run when TermOS makes a worktree** for a plan or a
  best-of-N: a `post-checkout` that runs something of the project would run what
  an agent wrote. In `termos worktree new` they do.
- **Your git filters do run.** When your own git settings name a filter
  (`filter.NAME.clean`, `smudge`, `process`) whose program lies in the project,
  git starts it when TermOS commits a task's work or checks it out, as with
  every `git add` of yours. An agent can change that program, and it runs as you,
  without a sandbox. Keep such programs outside the project.
- **Work is not thrown away.** When a task's changes cannot be merged
  (credentials, a repository inside, a second conflict), the plan stops, its
  worktree stays, and the end of the run says where it is and how to go on.
  `termos worktree restore` brings back what an unfinished task had done.
- **Conflicts are resolved by rerunning.** A task that conflicts twice
  stops the plan; the harness does not resolve conflicts by hand.
