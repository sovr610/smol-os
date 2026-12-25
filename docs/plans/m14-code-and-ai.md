# Plan: M14, coding with AI agents

The owner asked on 2026-12-25 how to make TermOS more useful for code and
AI, then for a plan of the results in the ROADMAP (D-129). This plan
splits them into seven milestones, M14a to M14g.

Each milestone works like every other one:
- Its "Ask first" questions go to the owner before it starts, and the
  answers become a `D-xxx` entry. Each question here comes with the
  answer this plan recommends.
- It ends with green `cargo xtask ci`, a demo, a commit, a summary and a
  stop for review.

The design below is the starting point, not a decision: where the
answers change it, the milestone's decision entry says so.

**How it was made:** six researchers worked separately: the agent CLIs,
competing products, protocols, evidence on code tools, developers' needs,
and TermOS's own gaps. Five sceptics then tried to disprove what they
found, in the vendors' sources and documents and in TermOS's code. Three
ideas turned out to be wrong and most of the rest were corrected. What
follows is what was left. [Evidence](#evidence) lists the sources and how
far each can be trusted.

## What the research says

1. **Some things are unsafe or broken today.** A cloned repository's own
   hooks run without a question, an agent's sandbox can be escaped
   through `.git`, and two of the three agent CLIs changed under TermOS
   this autumn. These come first (M14a).
2. **Checking an agent's work is the bottleneck.** This has the most
   consistent evidence. TermOS merges a harness task as soon as the agent
   says it is done, and its review window opens only on TermOS's own
   worktrees (M14c, M14d).
3. **The parts exist but are not joined.** Command blocks, tasks, agents,
   worktrees and language servers each work alone. A failing test cannot
   be handed to an agent in one step (M14b).
4. **Most people run one or two agents.** Depth for those comes before
   screens for many (M14e is after the checks).
5. **More tools for the model help less than checked results.** Raw
   debugger tools and overviews of the repository in the prompt did not
   help in the studies. See [Left out](#left-out-on-purpose).

## The milestones

| | What | Size | Builds on |
| --- | --- | --- | --- |
| **M14a** | Trust and repairs: a question before a repository's own code runs, the sandbox's holes closed, secrets kept out of commits, Codex and Claude Code panes repaired, the daily check green | L | M10d, M11c, M12b |
| **M14b** | Build, test and failing commands: a project's real tasks, task panels that agents can read, "send this to the agent", language servers for Claude Code | M | M5a, M12b, M14a |
| **M14c** | Review where you work: the review window on any folder, comments that reach any agent, read marks, the order files are shown in | M | M12a |
| **M14d** | Checks and undo: TermOS runs the tests itself before work counts as done; any agent's turn can be undone | L | M14a, M14b, M14c |
| **M14e** | Status and waiting: agents' own status reports, waiting for a command, one list of every agent, approvals from the command center | L | M10c, M12b, M14a, M14b, the M13 branch |
| **M14f** | First use and local models: a start page, a context that fits agent work, project rules, OpenAI's Responses API | L | M6, M7, M14a |
| **M14g** | Longer unattended work: following a pull request, summaries of long conversations, the harness's Linux sandbox, and three trials | L | M14b, M14d, M14f |

Sizes: **M** is about one milestone of the usual length, **L** about one
and a half.

**The order** is this:
- **M14a first:** it closes holes that exist now. M14b, M14d and M14f
  need its trust question.
- **M14b before M14d:** TermOS cannot run a project's checks until it
  finds them. Today it knows no `lint` or `check` task and runs the wrong
  tests for a pytest project.
- **M14c before M14d:** the review window is where the checks are shown.
- **M14e and M14f** can swap. Nothing measures how much TermOS's own
  agent is used next to the CLIs. TermOS already has both numbers (its
  journal, and the CLIs' logs), so the owner can look before M14f.

They can interleave with M12c to M12e and M13, except that M12c's phone
approvals need M14e, M12e needs M14a, and as below.

**The M13 branch:** `claude/trusting-brahmagupta-s3s693` has M13a to M13e
and M13g built and is not merged. It uses decisions D-118 to D-128, so
this plan starts at D-129.
- **M14a's marks, M14b and M14c** edit the same shell files, so the
  branch is best merged or rejected before them. It is possible without:
  someone then resolves the conflicts.
- **The rest of M14a** touches nothing it changed.
- **M14e must come after it.** Both change the attention code and the
  frontend protocol, and that branch already has the "command finished"
  events that waiting needs.

## Shared ground

These rules hold in every M14 milestone.

- **Text from others is data.** Command output, CI logs, review comments
  and a repository's files never become instructions silently. TermOS
  labels them, and in a window the user presses Enter. In the harness,
  only the output of TermOS's own checks and its reviewer's findings go
  back by themselves, labelled as data.
- **Secrets (D-017):** output is masked before it is stored or passed
  on. The masking moves from termos-ai to termos-core, because the shell
  and devkit need it and may not depend on termos-ai (ARCHITECTURE §4).
- **One way to run a project's command** (from M14b): its own process
  group or job, a time limit that stops all of it, no credentials in its
  environment, a capped and masked log. Best-of-N and the checks use the
  same one. TermOS's agent keeps its own `run_command` and writes the
  same kind of log, through code in termos-core (ARCHITECTURE §4:
  termos-ai may not use termos-devkit, nor the other way round).
- **No polling (D-028):** a wait is an event or a child process the user
  started, with a time limit. A window may look again only while it is on
  screen.
- **An agent never approves itself:** an approval is a person's key or
  click, in a window or, from M12c, in the signed-in web client. The
  control socket, palette commands and TermOS's MCP server cannot give
  one.
- **Hook changes ship together.** Codex asks the user to trust its hooks
  file again after each change, so one milestone makes them once.
- **Vendors' terms:** TermOS runs the vendors' own programs, signed in by
  their own flow (D-111).
- **New parsers** get a fuzz target: status reports (OSC 7501), the
  Responses stream, hook and trust files where TermOS parses them itself.

---

## M14a — Trust and repairs

**Goal:** TermOS never runs a repository's own hooks and commands without
asking, the sandbox holds, and the agent CLIs work in TermOS as they do
outside it.

### Asking before a repository's own code runs
**Today:** nothing checks. `claude -p` in a repository nobody has trusted
runs its hooks and starts its MCP servers without a question (seen with
Claude Code 2.1.358). The harness starts it that way, even to make the
plan. `termos worktree new` runs the repository's `[worktree] setup` the
same way.

**What is asked about**, found by a scanner in termos-devkit:
- `.claude/settings.json`, and `settings.local.json` when git tracks it:
  hooks, `env` and helper commands; hooks in skills' front matter;
- `.mcp.json`: the servers it starts;
- `termos.toml`: `[worktree] setup` and `servers`, and `[tasks]`, because
  a task becomes a command that unattended agents may run. M14b adds
  mise.toml's `[tasks]`.

**The question** comes once per repository, before planning, best-of-N or
a new worktree's setup:
- It lists what would run, and says that the scripts those commands call
  are not listed.
- The answer is stored with a hash of those files
  (`termos_core::trust`, keyed by the repository's main folder).
- A changed file asks again.
- A repository with none of these is asked about only when something that
  needs trust is first used there (language servers in M14b, project rules
  in M14f), and the question names it.

**The hash is checked in the folder each attempt starts in, just before
it starts.** An agent can add a hook in its worktree, and the next task
would run it. When the files changed during a plan, the next attempt runs
as untrusted and the plan goes on.

**Untrusted runs still work:**
- **Claude Code** gets `--setting-sources user`. That also drops the
  project's `CLAUDE.md`, so TermOS passes it as text. TermOS's own hooks
  and MCP server are in the user's settings and stay.
- **Read-only tasks** also get `--disallowedTools "mcp__*"`, trusted or
  not.
- **Codex** needs nothing: `codex exec` already ignores an untrusted
  project's settings. TermOS never passes it `--trust`.
- **Setup and servers** are skipped, and the worktree says so.
- **Tasks** are the detected ones only, not the repository's `[tasks]` in
  termos.toml or, from M14b, in mise.toml.

**What this does not cover,** said in the docs:
- **Gemini CLI's own window.** Its Trusted Folders feature is off by
  default, so a repository's settings apply there without a question. The
  harness does not run Gemini CLI.
- **The project's code itself.** An agent that runs a project's tests
  runs its code, trusted or not. That is what the sandbox is for.

**From scripts:** `termos harness run`, `best` and `worktree new` get
`--trust`. Without it and without a terminal they run untrusted and say
so. `termos trust [DIR]`, `--forget` and `--list` manage the answers.

TermOS never writes its answer into Claude Code's own files: that would
also trust the folder for the user's interactive sessions.

### The sandbox and `.git`
**Today:** TermOS's sandbox makes the whole workspace writable, `.git`
included. TermOS then runs git there without a sandbox. A planted `.git`
file that points at a prepared folder makes a plain `git add -A` run any
program (tested with git 2.43).

- **In the sandbox** (`sandbox::wrap`): the workspace's `.git`, folder or
  file, and the git folder it points to are read-only. On Windows the
  AppContainer gets the same, where its rights allow it, and the docs say
  what is left.
- **In the permission engine:** writing under `.git` always asks.
- **In TermOS's own git calls** (`worktrees::git_cmd`): the recorded git
  folder is named explicitly instead of believing the file, and
  `core.fsmonitor` and hooks are off for TermOS's housekeeping. Commits
  the user asks for still run the user's hooks.
- **What changes for the user:** a sandboxed `git commit` by TermOS's
  agent now asks to run without the sandbox. The harness already commits
  outside it.

This amends D-061 and D-108, which make the whole workspace writable.

### A command inside a command always asks
With `tools.command = "allow"`, `echo $(rm -rf src)` runs without a
question, although docs/agents.md says a substitution always asks.
- `decide_command` asks whenever the line has a substitution.
- `sh -c`, `bash -c`, `eval` and `xargs` count as hiding what runs.

### Secrets kept out of commits
**Today:** the harness commits with `--no-verify`, so the user's own
secret scanner never sees its commits. `termos worktree new` copies
`.env` files into its worktree, so agents there work beside real keys.

- **What is looked for,** in added lines only: the exact values in the
  project's `.env` files, read from the main checkout (at least 12
  characters, with a name like a credential's), private key blocks, and
  providers' key formats. The
  loose `token = …` rule that masks logs is not used: it matches ordinary
  code.
- **When:** `commit_all`, `termos worktree commit`, `merge` and `pr`.
- **What happens:** it stops and names the file and line, never the
  value. `--allow-secrets` passes once; the review window asks. In a
  plan, the task stops for the user.

### Codex panes
**Today:** since 0.157 Codex starts a shared background server for its
interactive window. TermOS installs the bare program, which that start
refuses once the account is signed in ("this CLI has no complete local
package"). Where a server does run, hooks and MCP servers get the
environment of the pane that started it, so marks land on the wrong pane.
This was read in Codex's source at 0.180.0 and has not been seen yet: the
milestone starts by reproducing it.

- **The shim adds `--no-daemon`** for interactive starts (no subcommand,
  `resume`, `fork`) of Codex 0.156 or newer, unless the user passed
  `--no-daemon`, `--remote` or `--cloud`. `[agents] codex-daemon = true`
  leaves it out; that gives up right marks for `codex agents`.
- **The full package** (`codex-package-<target>.tar.gz`, still checked
  against GitHub's digest) is installed with its folders kept. Versions
  installed before still start.
- **A successful task with a warning** is no longer counted as failed:
  the harness treats Codex's warnings (error items with severity
  `warning`) as errors today.

### Claude Code panes
- **Why a turn stopped:** the hook's `error` becomes words: too many
  requests, signed out, billing, server error, and so on. A 429 is not
  called a plan limit, because the hook does not say which it is.
- **Esc:** the `Interrupt` hook clears the pane's marks. It is registered
  only for Claude Code 2.1.335 or newer: older versions show a warning at
  every start for a hook they do not know.
- **Background work:** a finished turn with a subagent, workflow or MCP
  task running is still working. One with only background commands is
  done, "2 commands still run": a dev server never ends.
- **Switching accounts:** `CLAUDE_CODE_DISABLE_ACCOUNT_DIALOG=1` is set
  only when the user carries a conversation to another account in TermOS,
  who has just answered that question. Claude Code's reference does not
  list the variable, and this needs one try with two real accounts.

### The harness reads what the CLIs report
- **Plan limits** come from Claude Code's `rate_limit_event` with status
  `rejected`. A bare 429 is "try again". The word list stays for Codex
  and older versions.
- **Why it failed** is a kind (limit, sign-in, billing, connection,
  task), which M12e's fallbacks will use.
- **Every result** of a run is kept, not only the last.
- **Not done:** waiting for the limit's reset time. Its unit is not
  documented, so a real one has to be recorded first.

### Marks for TermOS's own agents
**Today:** an agent window that waits for an answer, and a harness plan
that waits for approval or has ended, tell nobody. Prefix `j` says "no
agent is waiting".
- `App` gains `attention()` in termos-core: needs you or done, with a
  short message. The desktop reads it when the window wakes and feeds
  the marks M12b made.
- The agent window reports approvals, questions and finished turns; the
  harness reports a plan to approve, and one that finished, failed or
  conflicted.
- `TERMOS_PANE` is taken out of the harness's children, so their hooks
  cannot mark the pane that started them.

### Smaller repairs
- **The outer terminal's variables** no longer reach panes: `TMUX`,
  `TMUX_PANE`, `TERM_PROGRAM` and its version, `ITERM_SESSION_ID`,
  `LC_TERMINAL`, `VTE_VERSION`, `KITTY_WINDOW_ID`, `WEZTERM_PANE`,
  `WT_SESSION`, `STY`, `ZELLIJ*`, `GHOSTTY_*` and `CLAUDECODE`. Programs
  believe them and talk to the wrong terminal. `TERM_PROGRAM` becomes
  `TermOS`, which a TermOS inside TermOS knows.
- **Gemini CLI:** sign-in and docs say who Google still serves with it
  (Code Assist Standard and Enterprise, Code Assist for GitHub, paid API
  and Vertex keys), and that free, Pro and Ultra accounts moved to
  Antigravity CLI on 2026-06-18. Google sign-in stays for the licences.
- **An MCP server that fails to start** shows the last lines it printed,
  masked.

### The daily check
It has failed since 2026-12-11, for two reasons on top of each other:
1. **Codex 0.176 hides skills' descriptions from the model.** The check
   looks for a sentence from one. This affects users too: Codex now
   chooses TermOS's skills by their names alone.
   - The check looks for the three names and their paths in Codex, and
     prints that part when it fails.
   - What the skills are for goes into TermOS's MCP server's
     instructions, which Codex does show the model.
2. **Claude Code no longer checks MCP servers in folders nobody
   trusted.** The check stops reading `claude mcp list` and looks in
   TermOS's audit log for the connection a real run made.

It also gains an interactive start of Codex on a terminal, with another
model provider (a signed-out Codex would pass even with the fault). Steps
after the Codex one have not run since 2026-12-10, so more may turn up.

### Tests
- **Trust:** a repository with a hook, an MCP server, `setup` and
  `[tasks]`: asked once, listed in words, asked again after a change,
  untrusted runs pass the right flags (stand-in CLIs), a hook added by a
  task does not run in the next one.
- **Sandbox:** the planted `.git` does not run its program, with real
  bubblewrap on Linux. Writing `.git` inside the sandbox fails.
- **Secrets:** each kind is found, ordinary code is not, the value is
  never printed.
- **CLIs:** the shim's arguments for each kind of start and version; the
  hooks' JSON as recorded; Codex warnings; a rejected limit.
- **Marks:** an agent window that asks is found by prefix `j` (desktop
  test with a mock model).
- **Panes:** none of the outer terminal's variables in a pane.

### Risks
- **One more question.** It comes only where a repository brings
  something to run, and again only when that changes.
- **Git inside the sandbox:** agents that commit themselves are asked
  more often.
- **The CLIs change weekly.** The daily check is what notices, so it must
  be green at the end of this milestone.

### Ask first
1. **How is a repository trusted?** Recommended: one question that lists
   what it would run, stored, asked again when those files change.
2. **What happens when it is not?** Recommended: the agent still runs,
   without the repository's hooks, servers and setup.
3. **Codex's shared background server in TermOS's panes?** Recommended:
   off, with a setting.
4. **A secret in a commit?** Recommended: stop, with a one-time override.
5. **Codex choosing skills by name only?** Recommended: explain the
   skills in TermOS's MCP server; leave the user's Codex settings alone.

---

## M14b — Build, test and failing commands

**Goal:** TermOS knows how a project is built and tested, a failing
command reaches an agent in one step, and agents can read the whole
output.

### A project's real tasks
**Today:** a fixed list by file name. A pytest project runs `unittest`,
finds no tests and fails. A folder with only a Makefile is "no project".
A pnpm project is offered `npm run start`, which it does not have.

- **Read:** `[tasks]` in mise.toml, Makefile and justfile targets, every
  `package.json` script with the package manager its lock file names
  (npm, pnpm, yarn, bun), and pytest where the project depends on it or
  sets it up, through uv where there is a `uv.lock`.
- **How they combine:** `termos.toml` wins, then named targets, then the
  language's defaults. A Makefile beside a Cargo.toml adds to it.
- **Kinds:** build, run, test, lint, check, format. A task gets a kind
  only by its name, so nothing else becomes one the harness may run.
- **What the harness may run:** `make`, `just`, `mise run` and package
  scripts are allowed exactly as written. Today every task also allows
  anything after it, and `make test deploy` would run `deploy`.
- **"No tests"** is a result of its own for best-of-N, where the runner
  says so (pytest and unittest exit with 5).
- **mise's own file tasks** are not read, and `termos task` says so.

### Task panels that can be read
**Today:** a failed task panel has no command block, so copying its
output gives nothing, and neither does an agent reading it.
- `termos task --wait` prints the OSC 133 marks around the command, and
  a new prompt mark before its own footer.
- It prints them only there: inside a marked shell they would replace the
  shell's own block.
- `termos task` returns the command's own exit status, not always 1.

### Send a failing command to an agent
`pane.ask-agent`, with a key, an entry in the pane's menu and one on a
failed block:
- **What is sent:** the command, its status and folder, and the end of
  its output, masked and marked as output.
- **To whom:** the agent working in that workspace or folder, including
  a `claude` typed into a shell, or TermOS's own agent. Where there is
  none, it offers to start one with this as the first message.
- **It is pasted, not sent.** The user adds a word and presses Enter.

### The whole output, kept
- **One runner** in termos-devkit replaces best-of-N's own: a process
  group or job, no credentials, a time limit that stops everything it
  started. Today's stops only the shell. For the sandbox it starts
  `termos sandbox run`.
- **One log per run** in the state folder, masked line by line, 10 MiB at
  most, readable only by the user, the oldest removed.
- **What agents get:** the last lines, and an id. `read_output` (in
  TermOS's agent and MCP server) reads a range or searches the log, so a
  first error far above the end is not lost.
- **Best-of-N** shows 200 lines instead of 30.

### Language servers for Claude Code
TermOS installs vtsls, basedpyright and others. Claude Code's official
plugins look for other names, and TermOS keeps its servers off `PATH`
(D-054).
- TermOS writes a Claude Code plugin whose `.lsp.json` starts the
  installed servers with the commands Neovim and Helix use, and loads it
  with `--plugin-dir` in the windows it opens.
- Only in trusted repositories: servers run the project's build scripts.
- **A trial for TermOS's own agent and the other CLIs** (new type errors
  after an edit) waits until this shows its use. It would count the type
  errors left at the end of a turn, not whole tasks solved: a 5-point
  change in those needs about 500 paired runs.

### A worktree that knows its task
- `worktree.new TITLE` gives the title to the agent as its first message.
  Today it is typed twice.
- It offers to bring uncommitted changes along (a stash applied in the
  new worktree, the original left as it is).

### Tests
- **Tasks:** a fixture project per kind; the harness's allowed commands
  for each; no task from a script that does not exist.
- **Panels:** a failed panel's block has its status and output (desktop
  test on a real PTY).
- **Ask:** the text pasted into a stand-in agent, masked, no Enter; the
  right agent of two; none running.
- **Logs:** the cap, the masking, the clean-up, a search.
- **Servers:** the generated `.lsp.json` matches `editor::resolve`.

### Risks
- **Reading Makefiles** without running make misses targets made by
  variables. TermOS lists the plain ones and says so.
- **Language servers use much memory,** often gigabytes for a large
  project, one set per window.

### Ask first
1. **mise's tasks:** read the file, or run mise? Recommended: read the
   file. Running mise in someone's folder runs their code.
2. **Send or paste?** Recommended: paste, and the user presses Enter.
3. **How long are logs kept?** Recommended: the last 50 runs, for 7 days
   at most.
4. **Language servers in Claude Code windows by default?** Recommended:
   off, offered in Settings, because of the memory.
5. **The key?** Recommended: prefix `e` ("explain"), which is free here and
   on the M13 branch.

---

## M14c — Review where you work

**Goal:** the review window works for the usual case, an agent in the
project you already have open, and is quicker on a second look.

- **Any git folder.** `review.open` in a folder that is not a TermOS
  worktree compares with the last commit or a base branch, and offers
  only Commit and Send.
- **Comments reach the agent that did the work:** one typed into a
  shell, or TermOS's own. Today they reach only windows TermOS opened as
  agents, so a second agent would start beside the first.
- **Read marks:** a file marked read stays so until its diff changes.
  The marks are kept in TermOS's state, not in the repository.
- **The order:** source files by size of change, then tests, then docs;
  lock and generated files folded at the end, never left out. One key
  goes back to path order.
- **Files the agent does not mention** in its last message are listed.
- **Open in the editor** at the line under the cursor.
- **Large repositories:** the window runs about seven git commands every
  3 seconds. It slows down where they are slow, and never takes git's
  index lock while an agent works.

**Tests:** a folder with a hooked shell agent gets the comments; marks
clear on change; the order; snapshots.

**Risks:** it could grow into a full review tool. Splitting changes and
syntax-aware diffs stay out.

**Ask first:**
1. **May TermOS commit in your own checkout from this window?**
   Recommended: yes, asking each time, with your hooks.
2. **Should TermOS keep a list of what the agents did each day,** across
   the CLIs? It would answer "what happened yesterday", from the CLIs'
   own logs. Recommended: titles and folders only, read when asked, and
   nothing new stored.

---

## M14d — Checks and undo

**Goal:** a task counts as done when the project's own checks pass on
exactly that code, and an agent's turn can be taken back.

### Snapshots
`termos_devkit::snapshots` stores a folder's state as a git tree through
a temporary index, without touching the user's index or branch. It took
about 0.1 s on this repository. Checks use its id to know whether a
result is still about the code on screen.

### Undoing a turn
- **When:** at each prompt, before the agent starts. The next prompt
  closes the turn, so a missing "end" does no harm.
- **For whom:** Claude Code, Codex, Gemini CLI (their hooks), and
  TermOS's agent (a callback from the binary), in any git folder.
- **In the window:** the turns with the files each changed. Restoring one
  file or a turn first saves the present state.
- **What it does not cover, said in the window:** files git ignores,
  files outside the folder, databases. The snapshots live in the
  repository, so deleting `.git` deletes them.
- **Limits:** a size limit, an off switch, old ones removed. TermOS
  registers its Codex hooks with a 3-second limit, and changing that
  makes Codex ask for trust again: a folder too large for it is skipped
  with a note.

This amends D-116, which says the hook returns at once.

### Checks TermOS runs itself
- **After each harness task that edits,** before its branch is merged,
  and from the review window: the project's check, lint and test tasks,
  through M14b's runner, in the sandbox.
- **The record:** command, status, time, the tree's id, the log. The
  window shows passed, failed, out of date, or never run, beside the
  agent's own summary, which is labelled as its claim.
- **A failure goes back to the same agent** with the real output, at most
  three times (`[harness] check-rounds`). Then the plan stops for the
  user. This replaces the part of D-113 and D-114 that merges a task as
  soon as it ends.
- **An independent review, once:** the harness already asks another
  vendor to review. Its findings go back to the author, and the checks
  run again. It never approves a merge.
- **Compare with the last turn** in the review window. Undoing one hunk
  there waits for M14e, which brings a reliable "working" state: undoing
  while the agent writes would conflict.

### Claude Code's own sandbox in the harness
Codex tasks already run in Codex's sandbox; Claude Code's do not.
- The harness turns on Claude Code's command sandbox (macOS, Linux and
  WSL2), refuses to run without it where the setting is `required`, and
  allows only listed hosts.
- The docs repeat what Anthropic says of it: it covers commands, not
  hooks and MCP servers, and is not a security boundary.
- This changes D-099 and D-100 (what headless CLIs may do).

**Tests:** a failing check keeps the branch out; a stale result; three
rounds then a stop; a turn that ran `rm` is restored; the user's index is
unchanged; two agents in one folder.

**Risks:**
- **A green check is not proof.** Tests miss much of what agents change.
  The window says what ran, not "verified".
- **Slow suites:** a project that names a `check` task gets check and lint
  after each task, and its full tests once, at the end of the plan.
  Without one, the tests run after each task.
- **Windows:** an AppContainer cannot reach local ports (D-108), so tests
  that open one need the sandbox off there, which TermOS asks about.

**Ask first:**
1. **After the third failure:** stop, or merge and mark? Recommended:
   stop.
2. **Snapshots in the repository** (small, lost with `.git`) or in
   TermOS's folder (safer, a full copy)? Recommended: the repository.
3. **Checks without a sandbox** where there is none (macOS)?
   Recommended: ask once per repository, with M14a's question.

---

## M14e — Status and waiting

**Goal:** agents say what they are doing in the terminal itself, an agent
can wait for a command, and one list shows who needs you. After the M13
branch is merged.

- **Programs' own status (OSC 7501).** Claude Code and Codex send it
  already. TermOS answers whether it supports it, shows working, blocked,
  done and error with progress on tabs and in the command center, and
  passes the most urgent one to the outer terminal. `tos status` sends
  it from scripts.
  - It works over SSH and in containers, where the hooks cannot reach.
  - Where a pane sends it, it decides the state. The hooks still give
    conversation ids.
  - Claude Code takes the status sign out of its title once a terminal
    says it supports this, so the tabs must show it in the same change.
- **Waiting.** `tos run --wait` returns the command's status; `tos wait`
  waits for a command, a text or an agent. TermOS's MCP server gets
  `run_in_pane` and `wait_for_pane`.
  - The server keeps the reply until the event: no polling.
  - They end before 300 seconds with "still running": Codex's limit.
    D-098 turned down a tool that waits because that limit was 60.
  - Panes an agent opened stay, with their status, until they are read or
    closed. The server handles calls side by side.
  - `run_in_pane` obeys the rules of `send_to_pane`, and is in the audit
    log.
- **One list of agents** in the command center: TermOS's own, the CLIs'
  panes, harness tasks (through a registry the binary hands over), and
  Claude Code's background sessions. Sorted by who needs you, with Go,
  Review and Stop.
  - The last come from `claude agents --json`, asked once per account and
    only while the window is open. It lists sessions in panes too, which
    are matched by conversation. Claude Code calls it a preview.
- **Allow and Deny** there for Claude Code and Codex, through their
  permission hooks.
  - Claude Code shows its own prompt meanwhile, and the first answer
    counts.
  - Codex waits for the hook first, so TermOS holds it only briefly, and
    only while nobody looks at that pane.
  - Questions and plans get Go, never Allow.
  - Listing and answering requests are open only to a signed-in frontend,
    never to the control socket, so M12c's web client can use them.
- **No idle sleep while an agent works,** with a longest time. Low
  battery and the lid still win.

**Tests:** the status parser's limits and a fuzz target; two sources in
one pane; a wait that ends on finish, text, exit and time; an approval
through the socket is refused.

**Risks:** the status protocol is a draft, and its specification could
not be read here: the format comes from Ghostty's parser and Codex's
source. Read it before building.

**Ask first:**
1. **Holding permission requests** changes D-116's promise that TermOS's
   hook never affects the agent. Recommended: yes, as a setting that is
   on, never without a person's answer.
2. **Sleep on battery** (D-123's 20 minutes)? Recommended: an agent at
   work holds it back for 2 hours at most.
3. **The newer MCP version and its tasks** now? Recommended: no. Nothing
   is broken without them, and Claude Code moves long calls to the
   background by itself.

---

## M14f — First use and local models

**Goal:** the AI shortcut leads somewhere, and a local model can do agent
work.

- **A start page** instead of the error, in termos-center: a CLI (install
  and sign in there), an API key (asked for once, into the keyring), or a
  model for this machine. Downloaded models count as a provider without
  settings.
- **A context that fits the work.** Today it is 4,096 tokens, and one
  12 KB file ends the conversation for good.
  - `[models] context = "auto"`: TermOS picks 64K, 32K or what fits, up
    to the model's own limit, and says when it is too small for agents.
  - TermOS chooses the number and llama.cpp places the layers. Left to
    llama.cpp, one model could take nearly all of a machine's memory.
  - The memory estimate is corrected first: it counts too much for hybrid
    models. This amends D-065 and D-066.
- **Conversations that survive a full context:** files and output sized
  to it, old tool results shortened, and a refusal for length shortens
  and tries again.
- **The project's rules:** `AGENTS.md`, or `CLAUDE.md`, in TermOS's
  agent, `termos agent ask` and the harness's API tasks, in trusted
  repositories, with a size limit and the file's name shown. Skills in
  `.agents/skills` by name, loaded when needed. The reason is that agents
  follow your rules; studies found little effect on results.
- **OpenAI's Responses API** for OpenAI. Its guide says some current
  models need it for tools, so TermOS's agent probably fails with them.
  This replaces D-059's choice against it.

**Tests:** a 12 KB read at 32K and at 4K; the chosen context on fixture
machines; a start page for each path, no key in the config; the Responses
stream recorded and fuzzed.

**Risks:** a longer context is slower and needs memory. Small machines
are told plainly that agents will not work well.

**Ask first:**
1. **Is TermOS's own agent used enough** to go before M14e? (Look at the
   command center's numbers.)
2. **Shortening old results** changes D-059 (conversations only grow).
   Recommended: yes, the full text stays on disk.

---

## M14g — Longer unattended work

**Goal:** work that goes on after you leave.

- **Following a pull request** TermOS or an agent opened: `gh` or `glab`
  waits for its checks, started by the user, with a time limit. The
  failed step's log and the reviewers' comments show in the review
  window and go to the agent when you say so. Never by itself: one large
  company's own numbers show about one in ten such fixes applied.
- **Summaries of long conversations** in TermOS's agent: older turns
  summarised, the user's own messages kept word for word.
- **The harness's Claude Code in TermOS's Linux sandbox:** the worktree
  and the account's folders writable, the rest of the home folder not.
- **Three trials,** a day or two each, then a decision:
  - **Codex on a local model.** The router can pass the requests on, but
    the llama.cpp TermOS uses drops Codex's MCP and patch tools.
  - **Antigravity CLI** for Google's personal accounts: whether its
    downloads have checksums (D-094), whether accounts can have their own
    folders (D-111), and what Google's terms allow.
  - **The MCP client's newer version,** sign-in and questions, if a
    server the owner uses needs them.

**Ask first:**
1. **Which of the three trials?**
2. **Google's terms** for a program that runs its CLI: the owner reads
   them before the second trial.

---

## Changes to planned milestones

- **M12c (remote access):** phone approvals stay, for what the vendors'
  own remote control does not cover: API-key accounts, TermOS's agent and
  the harness. They use M14e's methods.
- **M12d (hardening):** the network allowlist stays there, beside the
  macOS sandbox it needs. As drafted it cannot work: neither bubblewrap
  nor the AppContainer can reach a proxy on the machine's own address.
  On Linux it needs a socket bound into the sandbox and a forwarder
  inside. Pinning the GitHub Actions is the part to do first.
- **M12e (harness v2):**
  - **Done elsewhere:** the kinds of failure (M14a). Per-task undo is
    covered in git repositories by M12a's commit per task, and for panes
    by M14d.
  - **Claude Code** stays the user's own program, with its documented
    stream-json input and permission tool. The shared protocol (ACP)
    reaches Claude only through software built on Anthropic's Agent SDK,
    and Anthropic does not let other products offer claude.ai sign-in
    that way without approval.
  - **Codex** through its app-server. Starting a thread there can save
    the project as trusted without asking, so it needs M14a's question.
  - **ACP** for agents whose vendor ships it: Gemini CLI, Antigravity,
    opencode.
  - It is still two milestones: sessions, and the queue.

## Left out on purpose

- **A search index over the code by default:** small gains on average
  (0.3% in one vendor's live test, 2.6% in large projects), and TermOS's
  embedding models are weaker than the ones tested.
- **Debugger tools for agents:** on SWE-bench Verified two attempts with
  a shell beat one with a shell and one with a debugger.
- **An overview of the repository in every prompt:** it did not help
  agents find files sooner, and generated context files cost 20 to 23%
  more.
- **AI review that approves a merge.** A reviewer whose findings go back
  to the author does help, and is in M14d.
- **A memory of TermOS's own:** Claude Code has one.
- **Changed lines no test ran, and starting servers to see if they
  answer:** a project can name either as a task, and M14d runs it.
- **An embedded browser, agent teams in panes, A2A, MCP sampling and MCP
  Apps:** each is large. For the browser, one study (abstract only) shows
  a modest gain that did not hold up statistically; for the others no
  evidence was found. MCP has deprecated sampling.

## Evidence

**Seen or tested here (2026-12-25):**
- TermOS at 81920ae, run with a mock model: agents that wait without a
  mark, the wrong tests for pytest, empty task blocks, variables that
  leak into panes, the unanswered status query, `setup` run without a
  question.
- The git escape, with plain git 2.43.
- Claude Code 2.1.358 with fixture keys and a stand-in model: hooks and
  servers of an untrusted repository, and permission prompts beside a
  waiting hook.

**Read in the vendors' own sources and documents:**
- Claude Code: [permissions](https://code.claude.com/docs/en/permissions.md),
  [hooks](https://code.claude.com/docs/en/hooks.md),
  [headless](https://code.claude.com/docs/en/headless.md),
  [agent view](https://code.claude.com/docs/en/agent-view.md),
  [MCP](https://code.claude.com/docs/en/mcp.md),
  [legal](https://code.claude.com/docs/en/legal-and-compliance.md),
  [changelog](https://raw.githubusercontent.com/anthropics/claude-code/main/CHANGELOG.md).
- Codex at rust-v0.180.0: [start-up](https://raw.githubusercontent.com/openai/codex/rust-v0.180.0/codex-rs/tui/src/startup_orchestration.rs),
  [shared server](https://raw.githubusercontent.com/openai/codex/rust-v0.180.0/codex-rs/app-server-daemon/README.md),
  [features](https://raw.githubusercontent.com/openai/codex/rust-v0.180.0/codex-rs/features/src/lib.rs).
- [Gemini CLI's notice](https://raw.githubusercontent.com/google-gemini/gemini-cli/v0.74.0/README.md),
  [Ghostty's status parser](https://raw.githubusercontent.com/ghostty-org/ghostty/main/src/terminal/osc/parsers/program_status.zig),
  [llama.cpp's server at b11960](https://raw.githubusercontent.com/ggml-org/llama.cpp/b11960/tools/server/README.md).

**Studies, each with its limit:**
- [Independent review that goes back to the author](https://huggingface.co/papers/2610.34577):
  4 to 9.5 points more tasks solved; about 60 tasks, no Claude or GPT
  models.
- [Misaligned sessions](https://huggingface.co/papers/2605.29442): false
  self-reports in 22.58% of the 16,118 episodes where an agent went
  wrong; irreversible damage in 0.07% of them.
- [Tests miss agents' changed lines](https://huggingface.co/papers/2607.18057):
  44 Java and Python repositories.
- [Debugger tools](https://huggingface.co/papers/2611.08666) (abstract
  only) and [context files](https://huggingface.co/papers/2602.11988).
- **Seen only as search summaries, not to be quoted further without
  opening them:** the JetBrains, Sonar and LeadDev surveys that call
  review the growing cost (each sells or is paid by a related product),
  Jellyfish's figure of 84% running one or two agents, the studies on the
  order of files in a review (a modest effect), one company's figures on
  automatic fixes (one in ten applied is this plan's own sum), and one
  vendor's 0.3% and 2.6% for a code index.
- **No study was found** on read marks, undoing a turn, or type errors
  pushed after an edit. Those are judgement.

**Not checked:** Codex's failing start (read in its source), the names and
digests of its full package on GitHub, the account
dialog with real accounts, a real plan limit's fields, whether a
subscription covers `claude -p` for every plan, anything on macOS or
Windows.
