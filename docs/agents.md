# AI agents

An agent window is a conversation with a language model that can look at and
change your project: read files, search code, edit, run commands and fetch
pages. Every tool call goes through a permission profile, risky ones always
ask you first, commands run in a sandbox, and everything the agent does is
written to a tamper-evident audit log.

TermOS talks to the providers' APIs directly: Anthropic, OpenAI, Moonshot's
Kimi, and anything OpenAI-compatible (Ollama, vLLM, LM Studio, OpenRouter, and
TermOS's own [model router](models.md) for models on your machine). Models are never built in: the
window lists what your provider offers.

You can also open Claude Code, Codex CLI and other command-line agents in
TermOS windows ([external agents](#external-agents)). TermOS installs
[Claude Code and Codex CLI](#claude-code-and-codex-cli) for you, gives them
tools to work with its windows, and shows their usage in the command center.

## Quick start

Press `C-b a`. With nothing set up yet, [AI: get started](ai-start.md) opens: it
takes a key, tries it, stores it and writes the settings, or finds a model for
your computer. By hand it goes like this:

1. Add a provider to `~/.config/termos/config.toml`:

   ```toml
   [agents.providers.anthropic]
   kind = "anthropic"
   key = "keyring:anthropic"
   ```

2. Store its key (it is asked for without echo):

   ```sh
   termos secret set anthropic
   ```

3. In TermOS press `C-b a` (or the palette: "agent"). Pick a model from the
   list, then say what you want done.

`termos agent models anthropic` lists the models from the shell, which also
checks the key.

`termos agent ask "QUESTION"` asks once from the shell and prints the answer:
read-only, for scripts and for other coding agents
([skills.md](skills.md#termos-agent-ask)). `termos agent profiles` lists the
profiles.

## The window

```text
╭─ Agent · anthropic <model> ───────────────────────────────────────────╮
│ default · anthropic <model> · 12.4k in (9.1k cached) / 840 out · $0.02 │
│ › The tests fail. Please fix the bug.                                 │
│   Let me run the tests first.                                         │
│   ✓ $ cargo test                                                      │
│       … the command's output, as it runs …                            │
│   ✓ read src/lib.rs                                                   │
│   ? edit src/lib.rs                                                   │
│ ───────────────────────────────────────────────────────────────────── │
│ Allow? edit src/lib.rs                                                │
│ It asks because the profile asks before changing files.               │
│ -    a - b                                                            │
│ +    a + b                                                            │
│ y allow · a allow for this session · n refuse · Esc stop the turn     │
│ › ▏                                                                   │
╰───────────────────────────────────────────────────────────────────────╯
```

- **Enter** sends; **Alt+Enter** (or Ctrl+J) starts a new line; pasting works.
- **Esc** stops the current turn (the reply, or a running command). With
  nothing running and nothing typed, Esc closes the window. The conversation
  is saved either way.
- **PgUp / PgDn** or the mouse wheel scroll.
- When a call asks: **y** allows it once, **a** allows it for the rest of the
  session (not offered for calls that always ask), **n** refuses it (the model
  is told), **Esc** stops the turn. File changes show as a diff.
- The header shows the tokens used, the cost when the model's prices are known,
  and what sandbox commands run in.
- The line above the input shows how full the model's context is, once it is
  known: `context 12.4k / 200k` ([how much a model takes](#how-much-a-model-takes)).

The workspace, the folder the agent works in, is the focused pane's folder
when you open the window.

**Resuming:** `C-b A` (or "agent.resume") lists saved conversations; Enter
continues one. `termos agent history` lists them in the shell, and
[what the agents did each day](review.md#what-agents-did-each-day) lists them
with those of Claude Code, Codex and Gemini CLI. Conversations
are kept in `~/.local/state/termos/agents/` (mode 0600, tool output redacted);
`[agents] history = false` keeps none.

## The project's rules and skills

Many projects have a file that tells agents how to work in them, `AGENTS.md` or
`CLAUDE.md`. TermOS's agent can work by it, and by the project's skills. You are
asked once for each repository, before the first message:

```text
This project has rules for agents: AGENTS.md (3.1 KiB). Use them?
y use them · n work without them
```

- **y** uses them, **n** works without them. TermOS keeps the answer, also when
  the files change, and other windows that ask the same go on with it. What the
  agent does is asked about as before: rules cannot allow anything. In a
  [repository you trust](trust.md) TermOS does not ask.
- **Which files:** from the top of the git repository down to the folder the agent
  works in, in each folder the first of `AGENTS.md`, `CLAUDE.md` and
  `.claude/CLAUDE.md` that says something. Where two differ, the nearer one counts.
  A line that is only `@docs/style.md` stands for that file: a path from the file it
  is in, four files deep, inside the repository. A link that leads out of the
  repository is not read, and in a folder that is no repository there are no rules.
- **How much:** an eighth of what the model takes, at most 32 KiB (8 KiB when it is
  not known). The nearest files come first. When something is cut, the window and
  the model are told, and the model can read the rest of these files without
  asking, also above the folder it works in.
- **What the model does not get:** HTML comments and characters that nobody sees,
  as they can hide advice from you. Text that looks like a key is masked.
- They go with your first message; the window shows `Rules: AGENTS.md (3.4 KiB)`.
  When you open a conversation again and the files are others by then, the new
  text goes with your next message.
- `termos agent ask` cannot ask you: until you have answered, it works without them
  and says so. **`termos trust`** in the project asks, shows your answer and changes it
  ([trust.md](trust.md#rules-and-skills-for-agents)).

**Skills** are instructions for one kind of task, in a folder with a `SKILL.md`. The
agent sees their names and descriptions, and loads one with the tool `skill` when a
task calls for it. It may then read that skill's folder without asking.

- **Where they come from:** `.agents/skills` in the project (after a yes, as above)
  and `~/.agents/skills`, your own. Of two with one name the project's is used, and
  the window says so.
- **Left out:** skills with `disable-model-invocation`, and TermOS's own that are for
  other agents. `allowed-tools`, and commands in a skill's text (`` !`cmd` ``), mean
  nothing here.
- The list of skills takes 2% of what the model takes, at most 8,000 characters. Long
  descriptions are cut first.

**Chat marks.** Servers of local models read marks such as `<|im_start|>` in any text
as the beginning of another message, so a file could speak as you. TermOS puts a
space into such marks in everything a tool gives the agent, leaves out characters
that nobody sees, and tells the agent so. It does this for the providers of kind
`local` and `openai-compatible`, and for the others where `base-url` names another
server. Your files keep both: when the agent writes to one with its own tools, what it did
not change stays byte for byte, and marks get their form back.

## Providers

```toml
[agents.providers.<name>]
kind = "anthropic"        # anthropic | openai | kimi | openai-compatible | local
key = "keyring:<secret>"  # not needed for local servers
base-url = "…"            # each kind but openai-compatible has one (local: the model router)
api = "responses"         # only for servers with OpenAI's APIs: chat | responses (see below)
max-tokens = 32000        # most tokens per reply (default: the model's limit, at most 64000)
context = 32768           # tokens its models take, where the server does not say

[agents.providers.<name>.prices."<model id>"]   # US$ per million tokens
input = 3.0
output = 15.0
cache-read = 0.3          # optional
cache-write = 3.75        # optional
```

| `kind` | API | Default address |
| --- | --- | --- |
| `anthropic` | Messages API (version 2026-10-21), prompt caching on | `https://api.anthropic.com` |
| `openai` | Responses at OpenAI's own address, Chat Completions at any other | `https://api.openai.com/v1` |
| `kimi` | Chat Completions; its reasoning is sent back with its tool calls | `https://api.moonshot.ai/v1` |
| `openai-compatible` | Chat Completions: Ollama, vLLM, LM Studio, OpenRouter… | none: set `base-url` |
| `local` | TermOS's [model router](models.md), started when needed | found by itself (or set `base-url`) |

Examples:

```toml
[agents.providers.ollama]
kind = "openai-compatible"
base-url = "http://127.0.0.1:11434/v1"

[agents.providers.openrouter]
kind = "openai-compatible"
base-url = "https://openrouter.ai/api/v1"
key = "keyring:openrouter"
```

**OpenAI's two APIs.** OpenAI's current models use tools only through its newer
API, Responses, so a provider of kind `openai` uses that one at OpenAI's own
address (`api.openai.com`, and those of its regions, such as
`eu.api.openai.com`). Everything else gets Chat Completions, which nearly every
server has. `api` says otherwise, for example for a proxy in front of OpenAI.
Leave the servers on your own machine on Chat Completions: by the newer API,
Ollama does not say that a reply was cut off.

```toml
[agents.providers.work]
kind = "openai"
base-url = "https://proxy.example.com/v1"
api = "responses"
key = "keyring:work"
```

- **Nothing to be stored:** TermOS tells the server not to keep the
  conversation (`store: false`), and sends all of it each time.
- **The model's reasoning** comes back encrypted. It is saved with your
  conversation and sent back with it, so that the model can go on with its work.
  The window shows a summary of it, where OpenAI gives one: it does for
  organizations it has verified.
- **When you change `api`, `base-url` or `key`** of a provider, its conversations
  go on: open them again. The text and the tool calls go with them; the reasoning
  stays behind where the new server cannot read it.
- **Costs:** tokens of reasoning count as output. Newer models of OpenAI also
  charge for what is written to the cache: set `cache-write` in `prices`.

**Models you downloaded** with `termos model pull` need no entry: as soon as there
is a chat model, agent windows and `termos agent ask` have the provider `local`.
It is taken without a question when you configured no other. On this machine a
model can be too short for agent work (less than 16K tokens of context), or not
made to use tools; the window says so, and what to do ([how long a conversation can be](models.md#how-long-a-conversation-can-be)).

Costs are shown only for models with known prices: from `prices` in the config,
or from the provider's model list where it has them (OpenRouter's does). When a
provider cannot list its models, type the model's id in the picker.

### How much a model takes

A model takes a limited number of tokens: the whole conversation, with every
file and output in it, and the reply. TermOS learns the number from the
provider's list of models, or from the server when it refuses a conversation
that is too long. OpenAI's list does not have it, and **Ollama** neither
says it nor refuses: it leaves out the oldest part of the conversation without a
word. Set `context` for those, to what the server was started with (Ollama:
`OLLAMA_CONTEXT_LENGTH`). It counts for all models of that provider.

### When a conversation gets long

An agent reads much more than it says: files, searches, the output of commands.
TermOS keeps room for the work:

- **One result has its limit:** a quarter of what the model takes, and half for
  all calls of one answer together, but 60 KB at most (a command's output 30 KB).
  A long file comes in parts, and the agent goes on where it was cut. Of anything
  else it can [read the rest](#whole-outputs).
- **When the next request would not fit,** old results of tools are left out, the
  oldest first, until half of the room is free. In their place the model reads
  what was there and, where it can have it again, how:
  `[Left out by TermOS to save room: read_file src/net.rs, 312 lines. Read it again if you need it.]`
  The window says so.
- **Never left out:** what you said, the project's rules, the skills it loaded, and
  the results the model has not read yet.
- **When that is not enough,** the agent [summarises its older turns](#summaries).
- **Nothing is lost:** the saved conversation has every message and every result as
  the agent got it (`[agents] history = false` saves none).
- **Anthropic** leaves out old results by itself, from 60% on. TermOS asks for it,
  because its models refuse a conversation in which something was changed
  afterwards. The window says once when it begins.

If a provider refuses a conversation as too long all the same, TermOS makes it
shorter and tries again, twice at most. Then the last results are cut, too, where
they were too long together. When nothing more can be left out or summarised, the
window says so:

- **`n` and Enter** starts a new conversation in the same window, with what you
  said last on the line. The old one stays in the list (`C-b A`).
- **`u` and Enter** takes your last message back, when it was that one that was too
  long, such as a large paste. It is on the line again, and the conversation is as
  it was before it.

**Ollama:** with `context` set, TermOS leaves out old results before Ollama cuts
the beginning off, and with it the instructions. Without it, the window tells you
when Ollama seems to have read only a part of what it was sent. With it, that means
one of two things, and the window says which: nothing more can be left out, and `n`
and Enter starts a new conversation; or `context` is more than Ollama was started
with. If `context` is less than the model takes, the window says that, too.

#### Summaries

What the agent says and the files it writes are not results of tools, so after some
hours of work they fill the conversation alone. Then the agent goes on with notes
of its own in place of its older turns:

- **What the model gets then:** the project's rules and loaded skills, everything
  you wrote, word for word, a list by TermOS of the files the agent changed, the
  commands it ran and how they ended, the tools of MCP servers it called, each with
  a line of what came back, and what you refused; then the agent's own
  notes: what the work is for, what was decided and why, what did not work, what is
  done, what comes next. The latest steps follow as they were.
- **What others wrote** in a message that TermOS put together for you, such as the log
  of a failed check, is not your words: of a long one the beginning and the end stay.
- **In the window** the notes stand in full where they were made, and everything
  before them stays readable. Read them: if something is wrong or missing, say so in
  your next message, which is always kept word for word.
- **When:** the next request would not fit or takes more than 85% of the window,
  leaving out old results would not bring it down to half, and a summary frees at
  least an eighth more. With a model that takes 16K tokens that is at about 12K, with 200K at
  about 168K. To have it earlier, set `context` of the provider lower. A model that
  takes less than 16,000 tokens has no room for it.
- **What it costs:** one more request with nearly the whole conversation, most of it
  from the provider's cache, and the next one is read anew. Both count in the header.
- **Later ones** add to the notes. When these take more than an eighth of the window,
  they are written anew as one.
- **If the notes cannot be used** (empty, cut off, no notes at all, far too long, not
  shorter), the conversation goes on without them, and the window says why. Before
  it would end, the agent is asked for them once more. If there are none then, it
  goes on with your messages and TermOS's list alone.
- **Esc** while they are written stops the turn, and nothing has changed.

The notes are the agent's words and allow nothing: what needs your yes is still
asked. Keys in them are masked, as in the results of tools.

```toml
[agents]
summaries = "auto"     # "ask": the window asks each time · "off": never
```

With `"ask"` the window asks when it is needed: **y** summarises, **n** goes on
without, and then you are asked again when the conversation would end. Where
nobody can answer (`termos agent ask`, the harness), `"ask"` is as `"off"`. It is in
Settings, too, and counts for windows you open from then on.

### When a provider refuses

The window says what is wrong and what to do.

| What it says | What TermOS does |
| --- | --- |
| too many requests, overloaded, failed, no connection | tries again, four times in all, unless a part of the answer is there. It waits as long as the server asks, up to a minute; if that is longer, it says when to come back |
| the key is missing, wrong, or may not do this | stops. Store the right key ([AI: get started](ai-start.md) tries it first), then open the conversation again (`C-b A`) |
| no credit left, or a spending limit reached | stops: asking again would not help |
| the conversation is too long for the model | leaves out old results of tools, or summarises the agent's older turns, and tries again ([more](#when-a-conversation-gets-long)). When neither helps it stops: `n` and Enter starts a new conversation, `u` and Enter takes your last message back |
| an answer TermOS does not understand, such as a web page | stops. The `base-url` is wrong, the server does not have the API you set with `api`, or something else answered: a proxy, or a network that wants you to sign in |

A turn that ends this way counts as failed: the window asks for you, and
`termos agent ask` ends with status 1, also when a part of the answer was
already there.

**An answer that is cut off** is not a finished one either: it reached the most
tokens a reply may have (`max-tokens`), or the conversation fills all that the
model takes. The window says which, as far as TermOS knows; send a message to go
on. `termos agent ask` prints what is there and ends with status 1, and a task of
the harness is not done.

## Keys

API keys never go in the config. It names them, `keyring:<name>`, and they are
kept in:

- **the OS keyring**: the Secret Service on Linux desktops (GNOME Keyring,
  KWallet), the Keychain on macOS, the Credential Manager on Windows;
- or, where there is no keyring (bare metal, servers, containers), **the
  secrets file** `~/.local/share/termos/secrets.age`: an
  [age](https://age-encryption.org) file locked with a passphrase you choose.
  The first agent window asks for the passphrase, and the file stays unlocked
  until the server stops. A key you store or remove in a pane counts at once.

```toml
[secrets]
store = "auto"   # auto | keyring | file
```

`auto` stores a key in the keyring where one answers, else in the secrets file,
and looks for one in both, the keyring first. So a shell without a keyring (over
SSH, say) can make the file, and the keys in your keyring are still found on the
desktop. Such a shell does not see the keyring's keys: store them once more
there. When you store a key in the keyring while the file is open, an older one
of that name in the file is replaced too; a locked file keeps it, and
`termos secret set` says so.

```sh
termos secret set NAME      # asks for the value (or reads it from stdin), and says where it is
termos secret rm NAME       # from both
termos secret list          # which keys the config names, and whether and where each is set
```

Keys are kept out of logs, audit records, saved conversations and snapshots.
Agents' commands do not inherit environment variables that look like
credentials (`*_KEY`, `*_TOKEN`, `*SECRET*`, `AWS_*`, `SSH_AUTH_SOCK`…).

## Profiles and permissions

A profile says which provider and model to use and what the agent may do.
`agent.open` uses `[agents] default-profile` ("default"); `agent.open NAME`
picks another. `agent.with PROVIDER [MODEL]` uses the default one with another
provider.

```toml
[agents.profiles.default]
provider = "anthropic"         # default: the only provider configured
model = ""                     # empty: pick from the provider's list
instructions = "Prefer small commits. Run cargo fmt before you finish."
tools = { read = "allow", write = "ask", command = "ask", network = "ask", mcp = "ask" }
read-paths = ["~/notes"]       # readable besides the workspace
write-paths = []               # writable besides the workspace
allow-commands = ["cargo test*", "cargo build*", "git status", "git diff*"]
deny-commands = ["git push*"]
domains = ["docs.rs", "*.rust-lang.org"]   # fetch_url; empty: any, after asking
mcp-servers = []
sandbox = "auto"               # auto | required | off
```

Each class of tool is `allow`, `ask` or `deny`:

| Class | Tools |
| --- | --- |
| `read` | `read_file`, `list_dir`, `search_code`, `read_output`, `skill` |
| `write` | `write_file`, `edit_file` |
| `command` | `run_command` |
| `network` | `fetch_url`, and commands that ask for the network |
| `mcp` | MCP servers' tools |

Whatever the profile allows, these **always ask** (and `deny` still refuses):

- deleting files (`rm`, `find -delete`…), discarding changes (`git reset --hard`,
  `git checkout -- …`), rewriting history, force-pushing, pushing;
- installing or removing packages (`apt`, `pip install`, `npm install`,
  `cargo install`…), running a downloaded script (`curl … | sh`);
- running as another user (`sudo`), writing disks, stopping processes, changing
  the system;
- writing outside the workspace and `write-paths`, and reading or writing
  credentials (`~/.ssh`, `~/.aws`, keyrings…);
- writing in a repository's `.git`;
- changing git's settings (`git config`, `git -c`), which can name programs;
- a command inside a command, which TermOS cannot check: `$(…)`,
  backticks, `sh -c`, `… | sh`, `eval`, `xargs`, `trap`, a variable as the
  program;
- anything on the network, except `fetch_url` to a domain in `domains` when
  `network = "allow"`;
- every command, when the sandbox is missing or partial.

`allow-commands` patterns match the whole command line (`*` matches anything).
A chained command (`a && b | c`) is allowed only if each part is, and one with
a command inside it always asks. TermOS's own secrets
file is never read or written by tools.

TermOS reads these command lines; it does not follow what a program does. A
script, a test or `python -c` can delete files without a question. The
sandbox is what limits them.

`git add*` or `git commit*` in `allow-commands` lets the agent run them
without asking, with `.git` writable. The project's own git hooks and filters
then run that way too.

### Whole outputs

An agent sees the end of a long output. The first error is often far above.
TermOS keeps the whole output of the commands its agent runs, and of
[best-of-N](harness.md#best-of-n)'s tests, and gives the run's id (for the
tests in the task's details, and at the end of `termos harness best`):
`read_output` reads any part of it or searches it. So it is with every other
result that was too long for the agent: a page it fetched, a search, the answer
of an MCP server. Of those it sees the start. They are kept with
`[agents] history = false`, too.

- **Where:** `~/.local/state/termos/runs/`, readable by you only.
- **Masked** line by line before it is written, like the audit log.
- **Kept:** the last 50 runs, 7 days at most; of one run 10 MiB (its start and
  its end). What the agent has seen whole is not kept.
- **Read in parts:** at most 30 KB at once, and 500 characters of a line.

## The sandbox

[What is protected on your system](sandbox.md) says the most important in a minute, also
how to switch it on and off. Here are the details for the commands of TermOS's agent.

On Linux, `run_command` runs under **bubblewrap** ([macOS](#on-macos) and
[Windows](#on-windows) have their own):

- new mount, PID, IPC and network namespaces;
- the whole system read-only; the workspace and `write-paths` read-write; a
  private `/tmp`;
- the repository's `.git` read-only: what is in it can make git run
  programs, and you and TermOS run git outside the sandbox. A git command
  that changes the repository (`git commit`) asks, and then runs with
  `.git` writable, when it is not chained with other programs;
- `~/.ssh`, `~/.gnupg`, `~/.aws`, keyrings and similar folders hidden;
- the sign-ins of the coding agents (`~/.claude`, `~/.config/anthropic`,
  `~/.codex`, `~/.gemini`) and of package registries
  (`~/.cargo/credentials.toml`, `~/.npmrc`, `~/.pypirc`) hidden, also where a
  variable such as `CLAUDE_CONFIG_DIR` puts them. An agent CLI in the sandbox sees
  its own; `write-paths` shows a folder again;
- git's, GitHub's, GitLab's and Gradle's own hidden too (`~/.git-credentials`,
  `~/.config/git/credentials`, `~/.config/gh`, `~/.config/glab-cli`,
  `~/.gradle/gradle.properties`). `~/.m2/settings.xml` is not: Maven needs it;
- the runtime folder (D-Bus, ssh-agent and TermOS's own sockets) hidden, and
  every other Unix socket a program listens on when the command starts, except
  those that tell it the names of users (SSSD). The network does not matter for
  these. (An MCP server you set up still finds a database's.) Docker's and
  Podman's are always hidden: who may use one can start a container that has all of
  the computer's files. So are those with which WSL starts programs of Windows;
- what TermOS keeps about you hidden: conversations, audit logs, pane
  recordings, its log, the outputs of other runs, the accounts' sign-ins (an
  agent CLI in the sandbox sees its own account's);
- no network unless the call asked for it and you agreed. The
  [checks](checks.md) of a project have one of their own instead, with only
  themselves in it;
- none of root's rights, also when TermOS runs as root (in a container, say).

Inside it, TermOS adds a **Landlock** ruleset: writes only beneath the
writable folders, no TCP without the network, no signals to or abstract
sockets of processes outside.

It also refuses some calls to the system's kernel (**seccomp**): those that type
into your terminal, read the kernel's keyring, load code into the kernel, make
namespaces and mounts, or open unusual sockets. What you may notice:

| In the sandbox | What happens |
| --- | --- |
| `perf`, `cargo flamegraph`, `rr` | "Operation not permitted". They suggest changing a setting of the kernel; that does not help here |
| containers, bubblewrap, `unshare`, Chromium's own sandbox | they do not start. Give Chromium `--no-sandbox` |
| 32-bit programs on a 64-bit PC | most cannot open sockets, not even to themselves |
| 32-bit programs on a 64-bit ARM board | they end at once: "Bad system call" |
| io_uring | refused; most programs go on without it |

gdb, lldb, strace, valgrind and the compilers' sanitizers work. To profile, run the
command yourself in a pane. For an agent, `sandbox = "off"` in its profile takes the
whole sandbox away, and every command asks. Around a Claude Code whose own sandbox is
switched on, namespaces and mounts stay allowed: it needs them.

```sh
termos sandbox status                  # what this machine offers
termos sandbox run -- make test        # a command in the sandbox, this folder writable
                                       # (it says so where there is only a part of one)
termos sandbox run --net -- cargo fetch
termos sandbox run --git -- git commit -am x   # .git writable for this one
```

Install bubblewrap (`apt install bubblewrap`, `dnf install bubblewrap`). Before
version 0.5.0 it cannot hide sockets; `termos sandbox status` says so. Its last line
says whether calls to the kernel are limited: some old or small kernels cannot do that,
and commands then run without this part. A `bwrap`
in a git checkout, below the folder TermOS was started in, or in a folder that is
on your `PATH` without its full path, is not used: an agent could have put it
there.

### On Ubuntu

**Ubuntu 24.04** does not let bubblewrap start, also when its package is
installed: AppArmor keeps programs from making user namespaces. `termos sandbox
status` shows what bubblewrap says (`setting up uid map: Permission denied`, for
example). **Later releases** come with an AppArmor profile that lets bubblewrap
start, but no second one inside it. That is enough for TermOS's agent, and not for
the [harness](harness.md#claude-codes-sandbox) nor for Claude Code's own sandbox.
(That much is from the profile's text: we have not tried those releases.)

This lifts the rule for every program, until the computer starts again:

```sh
sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0
```

To keep it after that:

```sh
echo 'kernel.apparmor_restrict_unprivileged_userns = 0' | sudo tee /etc/sysctl.d/60-userns.conf
```

To have the rule again:

```sh
sudo rm /etc/sysctl.d/60-userns.conf && sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=1
```

The rule makes some attacks on the system's kernel harder. Without it every program
of yours can make user namespaces, as on most other distributions.

Without bubblewrap, Landlock alone still confines writes and blocks TCP, but
reads are not hidden and UDP is not blocked, so every command asks. Without
either (kernels before 5.13) commands run as they are and every one
asks, with a warning in the window. `sandbox = "required"` refuses to run
commands without a sandbox; `sandbox = "off"` runs them without one, and every one
asks then, too.

### On macOS

Commands run under **Seatbelt**, macOS's own sandbox. There is nothing to install.
`termos sandbox status` says `sandbox: Seatbelt`. A command:

- writes only in the workspace, `write-paths` and a temporary folder that TermOS makes
  for the workspace (`$TMPDIR`), and not in `.git`. **`/tmp` is closed:** a
  script that names it instead of using `$TMPDIR` or `mktemp` fails;
- does not see the folders and files [above](#the-sandbox), your keychains, cookies,
  mail, messages, calendars and contacts, what browsers keep, the keys of virtual
  machines (Colima, Lima, OrbStack, Podman, Rancher Desktop), and what other programs
  leave in the folders for temporary files. Unlike on Linux it is told "Operation not
  permitted" instead of finding them empty;
- has no network unless the call asked for it and you agreed. Without it servers on
  `127.0.0.1` do not work either, not even its own;
- reaches no Unix socket: no ssh-agent, Docker or tmux. With the network that stays so.
  Python's `multiprocessing.Manager` needs one, and does not work;
- does not get at your other programs: it cannot read their variables, type into their
  terminals or have them start something (`open`, `osascript`, `launchctl`).

| In the sandbox | What happens |
| --- | --- |
| `ps`, `sudo` and other programs with rights of their own | they do not start |
| `swift build`, Bazel, Nix | they make a sandbox themselves, and macOS starts none inside another. Give `swift build` `--disable-sandbox`; the one of Xcode 27 fails all the same, as it wants `/tmp`. `swiftc` works |
| Homebrew | answers questions (`brew --version`), but installs nothing: its folder is outside the project |
| `docker`, `podman`, `colima` | they do not reach their virtual machine |
| `git push`, `ssh` | no key and no password, also with the network: `~/.ssh`, the ssh-agent and the keychain are closed |
| a signed commit (`commit.gpgsign`) | fails, as the keys are closed. `git commit --no-gpg-sign` works |
| `pbcopy`, `pbpaste`, `open` | nothing is copied, pasted or opened |
| a development server | needs the network, also for `127.0.0.1` |
| the simulator (`xcrun simctl`) | is out of reach |
| `xcodebuild` | starts. We have not tried a whole build: it writes in `~/Library/Developer`, so expect it to fail |

Run these yourself in a pane.

TermOS tries at each start whether this holds: a write outside, a hidden file, a
connection and the variables of another program must all be refused. Apple promises
nothing for this sandbox and may change it. Where one gets through, or where TermOS runs in a
sandbox itself, `termos sandbox status` says why there is none, and every command asks.

**What it does not hide:** the names of files that change elsewhere, also in hidden
folders (development servers need the service that tells of them).
What a command leaves running goes on after it, in the sandbox.

### On Windows

Commands run in an **AppContainer**, Windows's own app
sandbox:

- they read what Windows lets every app read (the system, Program Files)
  and, of your own files, only the workspace, `write-paths`, [what was opened
  before](#what-stays-open-on-windows), and the
  toolchains on your `PATH` inside your profile (`~/.cargo`, mise's data and
  similar, and `~/.rustup`), read-only; the rest of your profile, keys
  included, is out of reach. So is the key for crates.io that lies in `~/.cargo`
  (`credentials.toml`): TermOS gives the things around it one by one, and what is
  new in `~/.cargo` with the next command. A folder that many programs share is not
  given for one of them: of `~/.local/bin` only that, not `~/.local`. But a tool in
  `~/.x/bin` brings all of `~/.x`, and with it a key that it keeps there, unless the
  key is one of those named [above](#the-sandbox);
- they write only the workspace, `write-paths` and what was opened before, and not a
  workspace's `.git`;
- there is no network unless the call asked for it and you agreed. Then it is the
  internet: no devices in your own network, and no servers on this computer. A program
  reaches a server on `127.0.0.1` that itself runs in the sandbox, with or without the network;
- `termos sandbox run --read DIR` gives another folder, read-only;
- the windows of agent CLIs with `sandbox = true` run in the same sandbox
  ([more](#windows-on-windows)).

| In the sandbox | What happens |
| --- | --- |
| node | does not begin with a script by itself, as it may not look at the folders above it: `node --preserve-symlinks --preserve-symlinks-main app.js` does. It does not hear from programs that it starts and waits for them, so `npm` scripts and test runners can hang |
| Python | works, but not `multiprocessing`, nor `asyncio`'s subprocesses |
| `git push`, `ssh`, Docker | no key and no way there |

Run these yourself in a pane.

#### What stays open on Windows

Windows opens a folder to the sandbox by rewriting the permissions of every file in
it, so the first command in a big workspace or toolchain takes a while. TermOS leaves it
open afterwards. No other program gains anything by that, but **the commands of the next
project can read and change the projects before it**, as there is one sandbox for all of
them. `termos sandbox reset` closes everything that was opened.
[Plugins](plugins.md#on-windows) each have a sandbox of their own.

Commands run on a pseudo-terminal, so colours and progress bars look as they do
in a pane; the window shows the output as it comes, the model gets it as plain
text (its last 30 KiB). The default timeout is two minutes, at most thirty.

## The audit log

Each session writes `~/.local/state/termos/audit/<session>.jsonl` (mode 0600):
one line per event (the session starting, every tool call with its redacted
arguments, the decision and why, a summary of the result), each holding the
SHA-256 of the line before it. Editing, removing or reordering a line breaks
the chain; the conversation file keeps the last hash, so cutting lines off the
end shows too.

```sh
termos audit list            # every log, checked
termos audit verify [ID]     # exits non-zero if a log was tampered with
termos audit show ID         # the entries, as JSON lines
```

The viewer ("audit.open" in the palette) lists the logs with their check and
shows each one's entries.

## MCP servers

```toml
[agents.mcp.files]
command = ["npx", "-y", "@modelcontextprotocol/server-filesystem", "."]
network = false          # its sandbox may reach the network
write-paths = []         # writable besides the workspace
env = { API_TOKEN = "keyring:files" }   # secrets are named here, too

[agents.mcp.tracker]
url = "https://mcp.example.com/mcp"   # streamable HTTP

[agents.mcp.other]
url = "https://other.example.com/mcp"
key = "keyring:other"                 # sent as a bearer token
# key-scheme = "Token"                # the word before it, if not Bearer

[agents.profiles.default]
mcp-servers = ["files", "tracker", "other"]
```

Only servers the profile lists start, when a session starts, and they stop
with it. Local servers run in the sandbox, like commands, without the network unless
`network = true`. `npx` and `uvx` download the server first: start it once in a pane, or
give it the network and the cache in `write-paths` (`~/.npm`, `~/.cache/uv`). On macOS
the sandbox refuses Unix sockets: name the one that a server needs, such as a
database's, in its `write-paths`. On Windows [node](#on-windows) works only in part, and
servers written for it may not start. Their tools appear
to the model as `mcp__<server>__<tool>` and follow the `mcp` rule.

The tools go to the model with every request. A server with many of them can take a
small model's whole context. The window then says which server's tools take how much,
and that a new conversation does not help: give the model a larger context, or take
the server out of `mcp-servers`.

A proxy that the environment names (`HTTP_PROXY`) is not asked for servers and models
on this computer.

TermOS speaks MCP's version 2026-07-28 with them, and the older ones since
2024-11-05 with servers that do not know it. It asks in the new way first, and
starts an old server that ends at that once more. One that says nothing makes
the first window ten seconds later. TermOS remembers both until it ends. A server
at an address that does not answer in half a minute is left out, and the window
says so. `termos config check` finds settings of a server that exclude each other.

This is about the servers of TermOS's own agent. Claude Code and Codex CLI have
their own, and sign in to them themselves.

### Signing in to a server

Many services want you to sign in in the browser, and give no key. The agent's
window then says `tracker wants you to sign in: Ctrl+L.` Ctrl+L opens a window
that prints the address of the service's page and opens it in your browser. Sign
in there; the window says when it is done, and the agent has the server's tools
in the same conversation. All your windows can use it from then on, also after
a restart.

Where there is no keyring (a server, the console, TermOS's own images), TermOS first
asks for the passphrase of its [secrets file](#keys), or has you choose one. That is
not the service's password. The agent's window asks for it once more after each start
of TermOS. Esc there goes on without that server.

The same in a shell:

```sh
termos mcp list                # the servers, and where you are signed in
termos mcp login tracker       # --no-browser only prints the address
termos mcp logout tracker      # forgets it, and tells the service
```

- **Over SSH** Ctrl+click on the address copies it; many terminals open it
  themselves. Your browser is on another computer and cannot come back to TermOS:
  it ends at an address that does not open. Copy that whole address, paste it into
  the window and press Enter. It is not shown.
- **What TermOS checks:** it asks and opens only `https` addresses (and `http`
  on this computer), prints the page's host, and refuses a service that does not
  protect sign-ins with PKCE, or whose page has nothing to do with it. Look at
  the host before you sign in: what a server says about itself is only its word.
  Where the page is at another host than the server, the window says for which
  server it is that you allow something there.
- **The tokens** are kept like your keys ([Keys](#keys)), under `mcp.tracker`,
  and are used for that address only. TermOS renews them by itself where the
  service allows it; two windows never do so at once. When a sign-in has ended,
  the window says so, with the same key.
- **If the page does not know TermOS,** the service has forgotten that TermOS
  registered there. `termos mcp logout tracker`, then sign in again. When TermOS
  notices it by itself, the next sign-in registers anew.
- **More rights:** when a server wants more than you gave it, the window names the
  whole line for `scopes`. Put it into the config, then sign in again.
- **It allows nothing:** each tool is still asked about, as your profile says.
- **An agent cannot do it for you.** `mcp.login` is among the commands it may not
  run, and while the window waits for you nothing can be typed there through
  TermOS's tools. One that you let run commands in a window can type `termos mcp
  login` there: the page then opens in front of you. Sign in only where you began it.
- A server has either a `key` or a sign-in. To sign in, its name has at most 40
  letters, digits, `-` and `_`.

A service that registers no new programs by itself needs an app of your own
there. Its id and secret go here:

```toml
[agents.mcp.slack]
url = "https://mcp.slack.com/mcp"
client-id = "1234567890.1234567890"
client-secret = "keyring:slack-app"    # termos secret set slack-app
callback-port = 3118                   # where the browser comes back to
scopes = ["search:read.public"]        # the rights to ask for
```

`callback-port` and `scopes` work for every server you sign in to. Without them
TermOS takes a free port, and asks for the rights the server names. With `scopes`
it asks for those and no others: some services renew a sign-in only when
`offline_access` is among them.

### Services

The lines for some services, from what their pages say. For Linear, Notion,
Atlassian and Slack we saw these pages only as search engines quote them. TermOS has
been tried with none of the services, only with stand-ins: tell us what you find.

| Service | `url` | How | Tried |
| --- | --- | --- | --- |
| GitHub | `https://api.githubcopilot.com/mcp/` | `key`, with a personal access token. It registers no programs | no |
| Linear | `https://mcp.linear.app/mcp` | sign in, or `key` with an API key | no |
| Notion | `https://mcp.notion.com/mcp` | sign in, every 180 days | no |
| Sentry | `https://mcp.sentry.dev/mcp` | sign in, every 30 days; or `key` with `key-scheme = "Sentry-Bearer"` | no |
| Atlassian | `https://mcp.atlassian.com/v2/mcp` | sign in. Your organisation must allow `localhost`, which it does unless somebody changed it | no |
| Slack | `https://mcp.slack.com/mcp` | an app of your own, as above. Give the app the redirect address `http://localhost` and the user scopes its tools need | no |

### When a server asks you something

A server can ask you something while one of its tools runs: a form, or a page to
open. The question comes up in the agent's window, with the server's name from
your config, whatever it calls itself. What the server says stands behind a bar.
When not all of it fits, the window says how many rows are missing: PgUp and PgDn
show them, and no key answers what is not in the window.

- **A form:** Tab and the arrows move, Space and ←→ choose, Enter goes on. Send
  is the row at the end, Decline the one after it. Limits are checked before
  anything is sent.
- **A page** is shown with its host and whole address. `o` opens it (where there is
  no browser, it copies the address and says so), `c` copies it, Enter says that you
  are done there, `n` declines.
- **Esc** cancels all that is open, and the tool goes on without an answer. Esc
  again ends the turn.

Your answers go to that server and nowhere else: not into the conversation, the
audit log (which notes the names of the fields) or a file. But a server can
repeat them in its result, which the agent reads. **Never type a password or key
there.** Servers may not ask for one in a form; TermOS declines a field that
looks like it, and says so. What you were typing when a question came up stays
in the message line.

## Claude Code and Codex CLI

TermOS installs both, runs them in its windows, lets them work with its
windows through its own MCP server, and shows their token use in the
[command center](center.md).

### Install

```bash
termos agent install claude
```

```bash
termos agent install codex
```

```bash
termos agent install gemini
```

Or open **◆ Menu → AI agents → Claude Code** (or Codex CLI, Gemini CLI):
when it is not installed, its window offers to install it. Google's
Antigravity CLI is there too, with a few things to know first:
[Antigravity CLI](#antigravity-cli).

- **What you get:** each vendor's own program. Claude Code comes from
  Anthropic's release site, Codex CLI from OpenAI's GitHub releases, Gemini
  CLI from Google's GitHub releases. No install script. Gemini CLI is a
  JavaScript bundle: TermOS has mise install Node.js 22 for it (without
  making it your default Node.js) and runs the bundle with it; its own
  updates are turned off, as TermOS updates it.
  Codex comes as OpenAI's whole package, with the helper programs it looks
  for beside itself.
- **Checked first:** the download must match the SHA-256 its vendor
  publishes (Claude Code's release manifest; GitHub's digest for the Codex
  and Gemini CLI files). A mismatch installs nothing.
- **Where:** `~/.local/share/termos/agents/` (Windows:
  `%LOCALAPPDATA%\termos\data\agents`), with `claude`, `codex`, `gemini` and
  `agy` in TermOS's own `bin` folder, which comes first on `PATH` in every
  TermOS window.
- **A given version:** `termos agent install claude@2.1.90`.
- **Needs `curl`** (and `tar` for Codex and Antigravity CLI), which Linux, macOS, Windows 10
  and later, and TermOS's bare-metal images have.

```bash
termos agent status          # versions, and whether the MCP server is registered
termos agent update          # all it installed, or `termos agent update codex`
termos agent remove codex    # your sign-in and settings stay in ~/.codex
```

**◆ Menu → AI agents → Update the coding CLIs** does the same as
`termos agent update`. Claude Code's own updater is off for TermOS's copy, so
its updates go through the same check. (Windows opened before you first
installed it get that setting the next time TermOS starts.)

**Codex's shared background server** is off for the windows it opens in
TermOS (`codex --no-daemon`). In that server, Codex's hooks and MCP servers
run as if in the window that started it, so TermOS would mark the wrong one.
`codex agents`, which needs the server, does not list those windows. To
use the server anyway:

```toml
[agents]
codex-daemon = true
```

### Codex on a local model

Codex can also ask a model on this computer, without an account: **◆ Menu → AI
agents → Codex on a local model**, or `termos agent external codex --local`. It
has a folder of its own then, and your usual Codex settings do not apply. What it
needs, and what to expect of it:
[Codex on a local model](models.md#codex-on-a-local-model).

### Antigravity CLI

Google's coding agent for personal Google accounts, `agy`. TermOS installs it
and opens it. What happens in it is up to you: you sign in, and you type.

```bash
termos agent install antigravity
```

**Before it installs it, TermOS tells you this, once, and asks:**

- **Google decides who may use it.** [Its terms](https://antigravity.google/terms)
  (point 6) allow running the unchanged program inside another one. Even so,
  some people report that Google closed Antigravity for them. Google says that
  the rest of the Google account is not touched, and that you can appeal.
- **Google's staff may read what you write there,** unless you switch "Enable
  Telemetry" off: the program asks at its first start, and `/config` has it
  later. Some of it Google uses either way. Models of other companies can need
  it switched on.
- **Who installs it accepts Google's terms.** They say so at their head.

Only `y` installs it. For scripts there is `--yes`.

**What TermOS does for it:**

- **Opens it:** from ◆ Menu → AI agents, the [start page](ai-start.md), as a
  [worktree's](worktrees.md) agent, with `agent.external antigravity`, or with
  `agy` in any TermOS window.
- **Adds its own MCP server** (`agy mcp add`) and [skills](skills.md). Google's
  command writes `~/.gemini/config/mcp_config.json` anew, without comments you
  may have there.
- **Shows how it stands** in the [list of agents](center.md) and on the tabs. It
  says so itself; TermOS adds no hooks.
- **Updates it** with `termos agent update`. Its own updater is off for the copy
  that TermOS installed. One you installed yourself is used as it is.

**What it leaves to you:**

- **Every message.** What the start page, a new worktree or a review would give
  an agent as its first message is put on the clipboard, and TermOS says which
  key pastes it. What you send to one that is open ("Ask an agent", a review, a
  saved command) is pasted there, and you press Enter.
- **Nobody else types there:** not another agent through TermOS's tools, and not
  a script with `tos` or `termos msg`. They are told why. That holds for its
  window, and for a shell in which you started it. Nor can they have your keys
  go to several panes with it among them; you can (`C-b S`).
- **The sign-in.** `agy` asks for it at its first start.
  `termos account sign-in antigravity default` runs `agy login`, and
  `termos account status antigravity` asks `agy login --status` (both need
  version 1.5.28 or newer). TermOS never reads the sign-in. With an API key
  instead of an account Google's command says that you are not signed in.
- **Signing out and removing it.** `/logout` in it, or `agy logout`. `termos mcp
  unregister antigravity` takes TermOS's server out of its settings; do that before
  `termos agent remove antigravity`, which deletes the program and nothing else. The
  [skills](skills.md) stay until you remove them.
- **One account.** Google's program keeps one sign-in for each user of the
  computer, together with Antigravity's editor and app. So there are no
  [accounts](accounts.md) to add or to switch, and no key.
- **Going on after a [restore](sessions.md).** The window comes back empty;
  `/resume` in it brings the conversation back.

TermOS never starts it for work of its own: it is no backend of the
[harness](harness.md). Its limits and tokens are not in the usage window, its
conversations not in [the days](review.md#what-agents-did-each-day), and its
turns cannot be [taken back](undo.md).

**Good to know:**

- On Linux it needs glibc in its usual place: there is none for Alpine, NixOS
  and TermOS's own images.
- It is large: about 130 MB to load on Linux, and 380 MB on the disk.
- The download is checked against the SHA-512 in Google's list of the release.
  That list is on the same server, and Google signs neither.
- TermOS takes the newest release there. That can be a day ahead of what
  Google's own updater offers. `termos agent install antigravity@1.6.4` takes
  that one.
- Antigravity's editor brings an `agy` of its own, which opens the editor.
  TermOS passes over it. Once the CLI is installed, `agy` in a TermOS window is
  the CLI.
- Another agent can start `agy -p` in a shell of its own, which Google's terms
  allow. TermOS does not hinder that; a rule in that agent's settings can.
  What it types into a shell right behind `agy`, before the program is there,
  is not held back either.
- **Not tried by us:** signing in, and a conversation. TermOS's tests have no
  Google account.

### Allow and Deny from one place

When Claude Code or Codex asks for a permission, you can answer in its window
or in the command center (`C-b C`): what it wants stands there, with **[Allow]**
and **[Deny]**. What can be answered there, and what is only shown:
[the list of agents](center.md#the-list-of-agents). It works through the CLIs'
[hooks](attention.md#how-termos-hears-from-the-agents), and is on:

```toml
[agents]
answer-from-center = true   # false: only shown there (Settings → Developer)
```

TermOS allows one call at a time. It never changes a call, and never adds a
rule to the CLI's settings: "don't ask again" is only in the CLI's own window.

### Sign in

The first start asks you to sign in: Claude Code with your Claude account or
an API key, Codex with ChatGPT or an API key. That happens in their own
program; TermOS never sees or keeps their credentials.

### TermOS's MCP server

Installing registers TermOS's MCP server (`termos mcp serve`) with each one,
so they can work with your desktop:

| Tool | What it does |
| --- | --- |
| `list_panes` | Every window: id, title, folder, size, how an agent there stands, which is focused, which is the agent's own |
| `read_pane` | The last lines of a terminal window (a build's or a server's output); keys it shows are masked |
| `read_output` | Any part of the whole output of a command TermOS ran, or the lines with some text in them, by the run's id |
| `send_to_pane` | Types into another terminal window, optionally pressing Enter |
| `open_pane` | Runs a program in a new window beside the agent's (a dev server, a watcher) |
| `run_in_pane` | Runs a command in a new window, [waits for its end](#commands-you-can-watch) and gets its exit status and last lines |
| `wait_for_pane` | Waits for another window: the end of its command, a text it prints, or the end of another agent's turn |
| `delegate_task` | [Hands a task to the other agent CLI](#agents-that-hand-tasks-to-each-other), once you allow it |
| `wait_for_task` | Waits for such a task and tells its answer |
| `open_file` | Shows a file in TermOS's viewer (images, Markdown, text) |
| `run_command` | Runs a TermOS command, as from the palette (`layout.select tiled`, `monitor.open`) |
| `notify` | Posts a notification on the desktop |
| `copy_to_clipboard` | Puts text on the clipboard |

- **Who decides:** their own permission rules, as for any MCP server.
  - Claude Code asks before a call, unless a rule of yours, its auto mode or
    its bypass mode decides.
  - Codex asks before the tools that can start programs: `send_to_pane`,
    `open_pane`, `run_in_pane` and `run_command`.
  - **"Don't ask again" covers the whole tool,** in Claude Code, Codex and
    Gemini CLI. If you say it once for a harmless command, the agent may run
    any other the same way.
  - **Codex asks before every `run_in_pane`:** TermOS sets that in Codex's
    settings. [Change it there](#codexs-settings) if you want to.
  - **Claude Code** can be made to ask before each call of these four tools,
    also in its auto and bypass modes, without offering "don't ask again":

    ```toml
    [agents]
    ask-each-run = true
    ```

    With `claude -p`, where nobody can answer, they are then refused.
  - What runs in a window runs with your rights, outside the sandbox the CLI
    has for its own commands.
- **Your answers stay yours:** while an agent waits for your answer, or a `termos`
  command asks you something (`[y/N]`, a passphrase), nothing
  can be typed into its window through TermOS's control socket: not by
  another agent's tools, and not by a script with `tos` or `termos msg`. What was
  typed before a `termos` command asks is no answer to it: TermOS throws it away,
  also when it was you. And
  only your own key or click answers one in the
  [command center](center.md#the-list-of-agents). Into
  [Antigravity CLI](#antigravity-cli) nothing is typed that way at any time.
- **TermOS's own rules,** on top:

  ```toml
  [agents.termos-mcp]
  register = true        # termos agent install registers it
  deny = []              # tools they may not use, e.g. ["read_pane", "send_to_pane"]
  deny-commands = [      # the default
    "session.quit", "client.detach", "workspace.kill", "pane.kill",
    "system.*", "session.lock", "clock.zone",
    "workspace.sync", "pane.sync", "pane.record", "paste",
    "layout.open", "snippet.run",
    "review.commit", "review.send", "review.follow",
    "worktree.at", "worktree.run", "mcp.login",
  ]
  ```

  `worktree.at` and `worktree.run` can push, merge and discard; an agent can
  still open a worktree's workspace. If you have a list of your own, add these
  two, `review.follow` and `mcp.login` to it. The list is about TermOS's commands:
  an agent that you let run programs in a window can type `termos worktree` or
  `termos pr follow` there, as in any shell of its own.

  A denied tool is not offered at all; `deny-commands` takes names, and
  `name.*` covers a group. Your list replaces the default one. Denying
  `open_pane` or `send_to_pane` denies `run_in_pane` too, and denying
  `read_pane` denies `wait_for_pane`, which gives a window's last lines.
- **Recorded:** every call goes to an audit log like the agent windows'
  (`termos audit list` shows `mcp-…` logs, with arguments redacted), and to
  the command center's history (tool names and decisions only). A command in a
  window is there before it starts, and again when it has ended.
- **Installed them yourself?** `termos mcp register` (or `register claude`)
  adds the server to the ones on your `PATH`; `termos mcp unregister` takes
  it out.

#### Commands you can watch

With `run_in_pane` an agent runs a build or its tests where you see them, and
goes on when they have ended.

- **The window** opens beside the agent's without taking you there. It floats
  when there is no room. It stays when the command has ended, with its exit
  status, until you close it or the agent's next one takes its place
  ([sessions.md](sessions.md#panes-that-stay)).
- **The agent gets** the exit status and the last 100 lines, with keys masked.
  TermOS keeps the whole output, of the last 50 runs and for 7 days, so the
  agent can search it with `read_output`.
- **A password** is yours to type. When the command asks for one, the window is
  marked as one that needs you, and the agent is told to leave it to you.
- **It runs with your rights,** outside the sandbox the CLI has for its own
  commands, and in TermOS's environment: not with the variables of the agent's
  shell.
- **If you stop the agent,** or it waits no longer, the command goes on.
  Close its window to end it. What a command leaves in the background with `&`
  usually ends with it.
- **How long it waits:** 4 minutes, unless the agent asks for less or more. Then
  it is told that the command still runs, and can wait again. Claude Code and
  Codex can fetch a result later (MCP's tasks); for them it can be an hour. In
  other CLIs one call ends after 280 seconds.
- **At the same time:** an agent and its subagents can make 16 calls that wait.
  They do not hold each other up.

#### Codex's settings

TermOS adds a table to Codex's `config.toml`, and keeps what you change in it:

```toml
[mcp_servers.termos]
tool_timeout_sec = 600           # how long Codex waits for one call

[mcp_servers.termos.tools.run_in_pane]
approval_mode = "prompt"         # ask before every command
```

Only `command`, `args` and TermOS's names in `env_vars` are put right when they
are not. A table of an older TermOS gets the rest when a Codex window opens.
Codex starts the server without its own environment; `TERMOS_PANE` in
`env_vars` tells the server which window it works for.

### Agents that hand tasks to each other

An agent in a window can hand a task to the other agent CLI: Claude Code asks Codex to
review its work, or Codex lets Claude Code look something up. It uses `delegate_task`,
and you can ask for it ("let Codex review this").

- **You say yes to each.** The question stands in the [command center](center.md)
  (`C-b C`) with who asks, for whom, everything that the helper is told, and what it may
  do. Without an answer in `[harness] ask-minutes` (15) it does not start. What is too
  long to be shown whole is refused.
- **What it may do.** Reviews, searches and planning read the agent's folder and change
  nothing. The other kinds change files in a copy of the project (a worktree, made from
  the last commit: what is not committed is not in it). The result stays on a branch until
  you review it: `plans.open`, `R`. In a folder without git, or without a commit yet, only reading is
  possible.
- **What it costs.** A helper runs on your Claude or Codex subscription, on the account in
  use, never on a paid API. When it reaches a limit it ends and says so; it neither waits
  nor goes to somebody else. At most three are at work or wait for your yes at once.
- **No chains.** A helper is in no window, and so cannot hand anything on.
- **Where it shows:** in the list of agents while it asks and works, in **Plans** as "for
  claude in 1:api", and in the audit log with your answer.

```toml
[harness]
helpers = "ask"     # ask, allow (without a question) or off
```

With `"allow"`, an agent that TermOS keeps [in a sandbox](#in-the-sandbox) still asks: its
helper works outside of that one, under the rules for [tasks of a plan](harness.md#what-the-agents-may-do).

### Skills

TermOS installs skills that teach Claude Code, Codex and the other coding
CLIs what TermOS offers: panes for servers and watchers, reading them,
opening files, notifications, its developer tools and `termos agent ask`.
See [skills.md](skills.md).

### The harness

One goal, planned into tasks and spread over Claude Code, Codex and your
API models, each task routed to the model that suits it:
[harness.md](harness.md), with the research behind its defaults in
[model-guide.md](model-guide.md).

### Several accounts

Keep several accounts of each (three Claude subscriptions, say), switch
between them, carry a conversation from one to another, and see each
one's usage and plan limits: [AI accounts and usage](accounts.md).

### Their usage

The command center counts their tokens next to TermOS's own agents: usage
by model (shown as `claude-code/<model>` and `codex/<model>`) and tokens over
time. It reads them from the session logs they keep (`~/.claude/projects`,
`~/.codex/sessions`), taking only the numbers, the model names and the
times; the text in those files is skipped, never kept or shown. Costs are
not computed for them (on a subscription there are none per token). Turn it
off with `[center] cli-usage = false`, or in Settings.

One window does show something of the text, when you open it: the list of
[what the agents did each day](review.md#what-agents-did-each-day), by title
and folder. The same setting turns the CLIs' part of it off.

An MCP server of your own that does not start says why in the agent's
window: the last lines it printed, with keys masked.

## External agents

`agent.external NAME` in the palette opens a command-line agent in a floating
terminal window, in the focused pane's folder. From a shell: `termos msg command.run
'{"command": "agent.external claude"}'`.

| Name | Program |
| --- | --- |
| `claude` | Claude Code (`claude`) |
| `codex` | Codex CLI (`codex`) |
| `gemini` | Gemini CLI (`gemini`) |
| `antigravity` | [Antigravity CLI](#antigravity-cli) (`agy`) |
| `aider` | aider |
| `opencode` | opencode |

Change one or add your own:

```toml
[agents.external.claude]
sandbox = true                        # the workspace and write-paths writable
network = "ask"                       # true (everywhere) | false | "ask" | "record": see below
hosts = ["crates.io"]                 # where it goes without a question
write-paths = ["~/.claude", "~/.claude.json"]   # what it changes besides the project

[agents.external.mine]
command = ["my-agent", "--tui"]
description = "My agent"
```

Without these lines there is no sandbox (`sandbox = false`), `network` is `true` and
`hosts` is empty; `write-paths` are the CLI's own folders. `termos agent presets` lists
them all.

### In the sandbox

With `sandbox = true`, on Linux and macOS, the CLI keeps its environment (its own keys)
and what follows holds. [On macOS](#windows-on-macos) this is not for Claude Code and
Codex. The CLI:

- **can write** the project's folder, its own settings folder and `write-paths`;
- **does not see** your other credentials and accounts, nor what TermOS keeps of
  your other work: conversations, recordings, saved sessions, its log, followed pull
  requests and where you are signed in;
- **does not reach the programs of your desktop.** The runtime folder and the
  sockets that programs listen on are hidden, for behind them any program can be
  started outside;
- **cannot control TermOS.** It has [an endpoint of its own](sessions.md#from-a-sandboxed-window)
  there: its window shows what it does and asks you, and it can read other panes, with
  keys masked, as far as `[agents.termos-mcp] deny` lets it. It cannot open a
  pane, type into one, or read the clipboard. (It can copy to it, as any program in a
  terminal can: look at what you paste.)

**What runs later, outside, is read-only:** hooks, rules, skills, commands, plugins,
the scripts that the CLI's settings name, and its instructions for every project; also
where one of these is a link into that folder or into the project. Claude Code's
settings are, too: change them (`/config`, `/hooks`, `/mcp`) in a window without the
sandbox. So are TermOS's own settings, whose folder can be in your project. Codex and
Gemini CLI keep your answers and their settings in one file, so that one stays
writable. When the window has ended, TermOS compares the CLI's files and tells you when
something changed in what it starts, allows or follows. It puts nothing back: you may
have done it.

Look at what it names before you start that CLI outside the sandbox. Until you say that
it is right, the [harness](harness.md) does not do that either: it gives Codex no task,
and Claude Code none outside of its sandbox.

```sh
termos agent changed        # what changed, of which CLI
termos agent changed --ok   # you have looked, and all of it is right
```

**What the CLI's other windows have at work** is out of sight: the scripts and helper
programs that a Claude Code or a Codex outside runs its commands with.

**So this does not work in there:**

- a commit, and taking back an agent's turn ([undo.md](undo.md)): `.git` is read-only;
- keys from an ssh-agent or GPG, and sign-ins from the desktop's keyring (Codex keeps
  those of MCP servers there where it can, Gemini CLI its key);
- opening a page in your browser, pasting a picture, sound, the connection to your
  editor;
- sessions in the background: they end with the window. A window of the command center
  for one of Claude Code's runs outside the sandbox, as that session does, and says so;
- Codex's "don't ask again" for a command: it says that it could not save the rule, and
  runs the command this once;
- `termos pr status`, as `gh`'s sign-in is hidden, and the tools of TermOS's MCP server
  that change something: they need its audit log.

**To let one thing in,** name it in `write-paths`. The list takes the place of the
default one, so repeat the CLI's own folders:

```toml
[agents.external.claude]
sandbox = true
write-paths = ["~/.claude", "~/.claude.json", "/run/user/1000/pulse/native"]   # sound
```

What is beside it stays hidden. Think about what is behind a socket first: an
ssh-agent's lets the CLI use your keys, and Wayland's shows it the clipboard and on some
desktops types for you. `bus`, `systemd`, Docker's and TermOS's own start any
program: with one of these there is no sandbox. A file of the CLI's named here can be
written again, such as `~/.claude/settings.json`.

**What it does not hold:**

- **The project itself.** What the CLI writes there can run later outside: `.claude/`,
  `.codex/`, `.mcp.json`, a Makefile, a repository that it makes itself. Look at the changes first. In your home folder
  everything is the project, `~/.bashrc` too: the window warns you.
- **The network,** which is on: what the CLI can read, it can send, and it reaches
  servers on this computer (`127.0.0.1`). On Linux TermOS can
  [ask you first](#a-window-that-asks-before-a-new-address).
- **Sockets** that are made after the window has started, in a folder that is not hidden,
  those in the project's folder, and before Linux 6.12 those without a file (X11).
- **Its memory and conversations:** the CLI can change the older ones, too, and a window
  outside the sandbox can go on with them.
- **Aider, opencode and CLIs of your own:** what they run from their settings folders is
  neither read-only nor compared. Of Antigravity CLI TermOS only knows its MCP servers
  and hooks.
- **Without bubblewrap** (Ubuntu since 24.04 does not let it start, see
  [above](#the-sandbox)) the window starts all the same, with Landlock alone, and says so
  in the session: the CLI cannot change other files then, but it can read your keys and
  control TermOS. With neither, and where macOS's sandbox does not work, it runs without
  one and says that.

**More about it:**

- **A window of another account** writes in that account's folder instead of the
  default one, which it does not see, apart from the settings and skills the two
  share and the scripts and texts that these can name: these are read-only. Other folders of yours in `write-paths` count there
  too.
- **The CLI's own sandbox** for its commands starts inside this one: Codex's always,
  Claude Code's when your settings for Claude Code switch it on (`sandbox.enabled`).
  TermOS then leaves out its rules from inside (Landlock) for files, with which it could
  not start. What is read-only is no wall then, as a program inside can move it aside.
  TermOS notices it when the window has ended. What is hidden stays hidden. When the
  CLI's sandbox cannot start in there at all, the window says so.

### A window that asks before a new address

*Linux, with bubblewrap.* Whatever an agent can read, it can also send somewhere: a
file it opened, a key it found. With `network = "ask"` its window reaches what the CLI
itself needs. For every other address on the network TermOS asks you:

```
 ›● asking   claude        Fix the login                                now
     /home/you/app
     │ Claude Code wants to reach crates.io
     · What it reads, it can send there: your files, too.
     · Not sure? Say No: the rest goes on, and a new window asks again.
     [This window] [Always here] [No]
```

**Switch it on** in Settings (Developer → "Claude Code asks first", and the same for
Codex and Gemini CLI), or in the file. New windows that TermOS opens go by it: from the
palette, the menu or the command center. **A `claude` that you type into a shell does
not:** it is in no sandbox, and nobody asks. (There, `termos agent external claude`
does.)

```toml
[agents.external.claude]
sandbox = true
network = "ask"
```

**Answer** in the command center (`C-b C`); the window's frame says so while something
is asked. There is nothing to answer in the window itself.

| Answer | Key | |
| --- | --- | --- |
| **This window** | `a` | until you close it |
| **Always here** | `w` | from now on: for this CLI, in this project and its worktrees |
| **No** | `d` | nothing goes there from this window. A new one asks again |

How to decide: is this what you asked it to do? `crates.io` fits when it adds a Rust
library, and `docs.python.org` when it looks something up. What counts of a long name
is its end: `github.com.evil.example` belongs to `evil.example`. A name with `xn--` in
it stands for other letters, which can look like those of a name you know. When in
doubt, say No. Only that one thing fails, and the CLI is told that you said no.

**What comes by itself:** Claude Code and Codex look for new plugins on `github.com` at
each start, and Gemini CLI for a newer version on `registry.npmjs.org`. The question says
so. All of them work without. Each site that Claude Code reads for you is a question,
too.

- **You have time.** The program waits ten seconds. After that it hears that you were
  asked, and that it can try again after your answer. The question stays. Many programs
  only show "403" then: tell the agent to try again.
- **A second question** comes when a name leads into your own network: your router, a
  computer in the next room, your company's servers, or this computer. A name from the
  internet that does can be a trick. Your yes is for that one machine. Behind your
  company's proxy this question does not come: only the proxy knows where a name leads.
- **At most three questions** of a window are open at a time. After twenty that you
  answered with No the window asks no more: all new addresses are refused until you
  open it again, and TermOS says so. An agent that asks for one address after another
  is up to something, or lost.
- **What you allowed for good** stands in `termos agent hosts`; `termos agent hosts
  --forget crates.io` takes it back, for open windows as well. Each answer is in the
  audit log (`answers-…`).
- **Without a question** go: what the CLI needs, `hosts` (`example.com`,
  `*.example.com`, `example.com:8080`), and for Claude Code the MCP servers, pages and
  hosts that you allowed in its own settings, [as in the
  harness](harness.md#what-it-reaches-on-the-network). Codex needs `chatgpt.com`,
  `api.openai.com` and `auth.openai.com`; Gemini CLI `cloudcode-pa`,
  `generativelanguage`, `aiplatform` and `oauth2`, all `.googleapis.com`. Their makers
  publish no such list, so more can come up. What their settings name is asked for, too.
- **Refused without a question:** telemetry and update checks. That takes
  `api.github.com` and `raw.githubusercontent.com` with it for Claude Code and Codex,
  and `storage.googleapis.com` for Claude Code, as they ask for these by themselves. If
  you need one in there (`gh`, an install script, some Go modules), put it into `hosts`.
- **Servers on this computer** need a name and a port in `hosts`: `127.0.0.1:8080`.
  MCP servers that you gave Claude Code are there by themselves, and so is the model of
  [Codex on a local model](models.md).

**`hosts` alone limits nothing:** it counts with `network = "ask"`.

**`network = "record"`** asks nothing and lets everything through, but writes down
where the window goes: `termos agent hosts` shows it. Use it for a day to see what your
work needs, copy that into `hosts`, and go over to `"ask"`.

**What was refused** stands in TermOS's log, each host once: `window.log.…` in
`~/.local/state/termos/log`. That helps when a program only shows "403".

**It does not start** when it could not ask: without bubblewrap (Ubuntu since 24.04,
see [above](#the-sandbox)) or with one older than 0.5.0, which cannot hide sockets, on
macOS and Windows, behind an `https://` or SOCKS proxy, or
where your company's settings for Claude Code name a proxy. The window says why. With
`network = true` it starts without the questions. Give Claude Code no `--settings` of
your own there: TermOS needs that option.

**New addresses are refused** when nobody can be asked: with `termos agent external`
in a terminal that is no window of TermOS, and while an older TermOS still runs
(`termos kill-server`). The window says so. After a restart the windows that come back
ask again; what you allowed for good stays.

**What does not work in there** is the same [as in the
harness](harness.md#what-it-reaches-on-the-network): ssh, databases, programs that take
no proxy from the environment, a dev server seen from your browser, and signing in by a
page that comes back to `localhost`: sign in once in a window without it.

**What it does not hold.** Nobody looks at what is sent to an address that you allowed.
Started in your home folder, the CLI can write where other programs run it later,
outside, and what you allowed for good stands in there, too: start it in a project's
folder.
What the account's settings say of addresses does not count any more when it changed
while a sandboxed window of Claude Code was open: neither for the next window nor for
the harness, until it says something else. TermOS names the file; put what is right into
`hosts`.

### Windows on macOS

**Claude Code and Codex are not in TermOS's sandbox there.** They make one themselves
for the commands they run, and macOS starts none inside another: in ours they could run
nothing. With `sandbox = true` the window says so, also in the session, and starts them
with their own:

- **Claude Code** gets its sandbox switched on for this window, and may not run a
  command without it when that fails, unless you give it `--settings` yourself. Its own
  settings say the rest, also which commands they leave out (`excludedCommands`).
- **Codex** has its own on by itself. TermOS changes nothing in it.

Such a sandbox holds the commands that the CLI runs, not the CLI: its hooks and MCP
servers, and what it reads and writes itself, are as without one. It can control TermOS,
and `network = false` does not count.

**The other CLIs** (Gemini CLI, Antigravity CLI, aider, opencode and your own) are in
TermOS's, as on Linux, with these differences:

- a sandbox that Gemini CLI makes itself does not start in there. Leave it off;
- a sign-in that is kept in the keychain is out of reach. Give a key in a variable, or
  use the window without the sandbox;
- a socket that `write-paths` names is let in, but not one in a folder that it names;
- what the CLI leaves running when its window closes goes on, in the sandbox, and can
  still write in its folders. TermOS compares the files when the window has ended.

### Windows on Windows

With `sandbox = true` a CLI runs in the [same sandbox](#on-windows) as the commands of
TermOS's agent. It reads and writes the project, its own settings folder and
`write-paths`, and cannot control TermOS. Three things are less than on Linux:

- **What it writes into its own settings** (hooks, skills, MCP servers) runs outside the
  sandbox in the next window without one. This is neither read-only nor compared here.
- **What was opened for the window stays open:** the account's folder, and the settings
  that it shares with `~/.claude`. The commands of TermOS's own agent can read and
  change them from then on, the CLI's sign-in too, until `termos sandbox reset`.
- **The marks** that say that an agent needs you or has finished do not come from in
  there, and TermOS's MCP server has no way to TermOS.

With `network = false` the CLI does not reach its own service. `network = "ask"` is not
possible here.

## Limits

- A long conversation goes on with the agent's own [summary](#summaries) of its older
  turns. How good that is depends on the model: small local ones forget more. It was
  tested with stand-ins for models, not with real ones. The list of files has those
  the agent wrote with its own tools, not what its commands changed.
- What you wrote yourself is never shortened. When it alone fills the model's context,
  start a new conversation.
- The agent sees text, not images.
- Where a file has a key, the agent reads `[redacted]`. It can change what is around
  it, but not replace the whole file with that in the key's place: TermOS refuses.
- An agent on a local model does not see characters without a shape, so it cannot find or
  change them. In a command it runs, it has to write a chat mark without the space
  itself.
- An agent's commands cannot run what is in a skill's folder on Windows, unless the
  skill is in the project: the sandbox there does not see it.
- A server that speaks MCP's older versions over HTTP, and sends nothing while it
  waits for your answer, is given up after five minutes. The question goes with it.
- On Windows `cmd`'s `del` is refused in the sandbox. `rmdir` and
  PowerShell's `[IO.File]::Delete` work.
- Where `.git` is a link, a sandboxed command can replace the link (not on macOS);
  what it leads to stays read-only.
