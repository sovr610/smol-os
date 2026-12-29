# AI: get started

An AI agent is a program you talk to. It answers questions, and in a project it
can read files, change them and run commands, when you allow it. This page of
TermOS leads you to one.

It opens by itself when you ask for an agent and nothing is set up yet: with
`C-b a`, the **AI** icon on the desktop, **New conversation** in the menu, or a
failed command you want to ask about (`C-b e`). You also find it as

- **Get started** in ◆ Menu → AI agents, in the command center's AI tab and in
  an empty usage window;
- "AI: get started" in the palette (`start.open`).

What you had typed for the agent is kept, and goes to the agent you choose. In
TermOS's own agent it is in the prompt, not sent yet; an agent CLI gets it as
your first message. For Antigravity CLI, and when you close the page instead, it
is on the clipboard.

`↑` `↓` and Enter, or the mouse, choose. `Esc` goes one step back.

## Which way is for me?

| | Costs | Where your words go |
| --- | --- | --- |
| **Claude Code, Codex, Gemini or Antigravity** | a plan you have, or by use | to Anthropic, OpenAI or Google |
| **An API key** | by use | to the company whose key it is |
| **A model on this computer** | nothing | nowhere |

You can use more than one, and add another later.

**What can it do on my computer?** TermOS's own agent asks before it runs a command, and
its commands run in a [sandbox](sandbox.md) where your system has one. Claude Code, Codex,
Gemini and Antigravity ask by their own rules; TermOS can put them in a sandbox when you
[switch it on](sandbox.md#switching-it-on-and-off).

## Claude Code, Codex, Gemini or Antigravity

Each line says how the program stands here: not installed, not signed in, or
signed in, and as whom. Enter does the next step:

1. **Install** downloads the official program and checks it.
2. **Sign in** is the program's own; TermOS never sees your login. For Gemini
   CLI the next step is an API key: signing in there is only for companies'
   licences. Personal Google accounts have moved to
   Antigravity CLI.
3. **Open** starts it, in this window's place. When it ends at once, the window
   stays and shows why.

**Antigravity CLI** is Google's, and only you type there: TermOS tells you what to
know about it and asks before it installs it, and your message is on the
clipboard for you to paste ([more](agents.md#antigravity-cli)).

The first two run in a window of their own. Close that when it is done, and the
page shows the next step. More: [AI accounts](accounts.md).

## An API key

A key is a password for programs. TermOS's own agent uses it to talk to a
company's models, and you pay for what you use.

1. Choose whose key it is. The next page has the address where you get one;
   **Open that page** (Ctrl+O) opens it.
2. Paste the key. You see a few dots, never the key nor how long it is. Pasting
   again replaces it.
3. TermOS asks the company whether the key is right. A wrong one is said, and
   not stored.
4. The page says where the key is now: in your computer's keyring, or in a file
   that is locked with a passphrase ([keys](agents.md#keys)). The first time,
   you choose the passphrase. Write it down: nobody can open the file without
   it.
5. Enter opens the agent. It asks which model to use.

**Another server** is for one of your own or your company's: Ollama, LM Studio,
vLLM and others that speak OpenAI's API. Type its address, like
`localhost:11434`. TermOS finds the usual `/v1` below it. Without a key, just
press Enter.

TermOS writes a provider into your [`config.toml`](agents.md#providers), with
the key's name, never the key. A provider that is there already only gets its
key. When one in your settings lacks its key, the page says so and offers it
first. A key goes only to the address the page names: for a company's own proxy
that is the proxy, listed under its name in your settings, and not the company.

New conversations use the new one, unless you have chosen another in your
default [profile](agents.md#profiles-and-permissions), or have several and are
asked each time.

## A model on this computer

The page says what your computer is good for, and which models are here already.
Enter on one of them opens TermOS's agent with it. Where Codex CLI is installed,
`c` opens [Codex on it](models.md#codex-on-a-local-model), without an account.
**Codex on a local model** in the menu leads here as well, when there is no model
yet or more than one; then Enter is for Codex, and `t` for TermOS's agent.

**Find a model** searches the [Hugging Face Hub](https://huggingface.co), where
models are published. With nothing typed you see the most downloaded ones of a
size that can fit. TermOS looks at each and puts the best for your computer
first:

- **good for agent work**, **for short talks only**, **can talk, but hardly work
  with files**, or **too large for this computer**;
- fast, on the graphics card, or slow, without one.

The first list leaves out models whose names say that they were changed to
refuse nothing. A search finds them.

Enter on a model shows its size, its licence and its page. **Download** fetches
it:

- you are asked first when it takes more than half of the free disk;
- you can close the window: the download goes on as long as TermOS runs, and
  TermOS says when it is done;
- **Stop** keeps what is there, and **Go on** continues from it. So does
  **Download** on the same model after TermOS was started again;
- a connection that breaks is tried again;
- there is one download at a time.

The first answer takes a while: TermOS then gets llama.cpp, the program that runs
the model. More: [local models](models.md).

## When something does not work

| It says | Do this |
| --- | --- |
| does not know this key | Copy the key again, all of it. A key for Moonshot's platform in China belongs to another address: the page names it |
| cannot reach … / Nothing answers at … | Check the network, or whether your server runs |
| does not list its models | The address is not the server's API. It often ends in `/v1` |
| it has no models yet | Load a model on that server first |
| its owner gives the files only to people who asked for them | Ask for access on the model's page, and give TermOS [a token](models.md#finding-and-downloading-models) |
| another window or program is downloading it already | Wait for that one, then choose **Go on** |
| Your settings have an error | Mend the line it names in `config.toml`; nothing is set up before |
| Your settings name … for new conversations | The default profile names a provider that is not there. A new one takes its place |
| other ways to an AI agent | An agent that could not start: Enter opens this page from TermOS's own; for a CLI, open it from the menu |
