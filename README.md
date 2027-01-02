# TermOS

**A terminal-first operating system.** The whole desktop lives in the
terminal, with movable, resizable and overlapping windows, workspaces, a
command palette, built-in apps and high-end terminal graphics. Think "tmux
grown into a full desktop environment". It's developer-first, with
toolchains, editor and LSP/DAP built in, and AI-native, with sandboxed agents
and local model inference.

TermOS runs in two modes:
- **Hosted:** a normal program inside any terminal on Linux, macOS or Windows.
- **Bare metal:** a Linux + Buildroot image that boots straight into TermOS and draws to the display through DRM/KMS. Targets are x86_64, aarch64 and Raspberry Pi.

## Status

The first release, 0.2.0, is being prepared. Most of the plan up to milestone
M14g is built. You get:
- panes, floating windows, workspaces and layouts, with keys or the mouse;
- sessions that go on when you detach, and come back after a restart;
- a command palette, key hints, copy mode, and settings that apply at once;
- Claude Code, Codex, Gemini CLI, Antigravity CLI and TermOS's own agent in
  windows, and one list that says which of them needs you;
- the same desktop in a browser, on a phone, or from another computer.

[ROADMAP.md](ROADMAP.md) says what is done and what comes next.

## Try it

TermOS needs the Rust toolchain pinned in `rust-toolchain.toml`; rustup
installs it automatically.

```bash
cargo run --release -p termos-cli
```

Press **Ctrl+B**, then:
- **%** splits the pane;
- **f** floats it;
- **c** opens a new workspace.

**Ctrl+Space** opens the command palette. Pause after Ctrl+B and a panel lists
every key. [docs/getting-started.md](docs/getting-started.md) has the full
guide.

## Build and test

```bash
cargo xtask ci
```

That runs everything CI runs: fmt, clippy, tests and the repo checks.

```bash
cargo xtask perf
```

That checks the latency, idle-CPU and memory budgets on a release build
(Linux only).

## Documentation

- [docs/getting-started.md](docs/getting-started.md): using TermOS.
- [docs/sessions.md](docs/sessions.md): detaching, SSH, restoring sessions, scripting with `termos msg`, waiting for a pane.
- [docs/remote.md](docs/remote.md): TermOS in a browser or on a phone, links to look at a session, another computer's TermOS over SSH.
- [docs/tos.md](docs/tos.md): the `tos` command in every pane.
- [docs/ai-start.md](docs/ai-start.md): the first AI agent: an agent CLI, an API key or a model on your computer.
- [docs/agents.md](docs/agents.md): AI agents: providers, keys, permissions, the sandbox, audit logs; Claude Code and Codex in TermOS's windows.
- [docs/sandbox.md](docs/sandbox.md): what is protected on your system and what is not, how to switch it on and off, what to do when something does not work in there.
- [docs/skills.md](docs/skills.md): what TermOS teaches the coding CLIs that run in it.
- [docs/installing.md](docs/installing.md): packages for each system, shell completions, moving your settings to another machine.
- [docs/gallery.md](docs/gallery.md): themes, layouts and widgets to install, signed.
- [docs/bare-metal.md](docs/bare-metal.md): TermOS as the whole system: installing from the live ISO, updates, Wi-Fi, building images, booting them in QEMU, the console.
- [docs/releasing.md](docs/releasing.md): making a release: the signing keys, the tag, the draft.
- [docs/models.md](docs/models.md): local models: Hugging Face downloads, what fits your machine, llama.cpp, the model router.
- [docs/packages.md](docs/packages.md): the dev rootfs (Debian, apt without root) and the package manager over mise, the dev rootfs, your system and Podman.
- [docs/trust.md](docs/trust.md): what a repository may run by itself, and the question TermOS asks first.
- [docs/undo.md](docs/undo.md): taking back an agent's turn, or one file of it.
- [docs/checks.md](docs/checks.md): the project's tests and linter run by TermOS, in the sandbox, and what a result says about the code.
- [docs/review.md](docs/review.md): reviewing what changed in any git folder, answering the agent that did it, committing; what the agents did each day.
- [docs/worktrees.md](docs/worktrees.md): a git worktree per task, with its own branch, ports and workspace; merging it or opening a pull request.
- [docs/pull-requests.md](docs/pull-requests.md): following a pull request on GitHub or GitLab: its checks, logs and comments, and handing them to your agent.
- [docs/center.md](docs/center.md): the command center: every agent in one list, Allow and Deny, costs, the machine.
- [docs/attention.md](docs/attention.md): the agent that needs you marked and one key away, agents continuing after a restore, command blocks (jump between prompts, copy one command's output, failed commands marked).
- [ARCHITECTURE.md](ARCHITECTURE.md): how the system is put together.
- [ROADMAP.md](ROADMAP.md): milestones M0–M14g and open work.
- [DECISIONS.md](DECISIONS.md): the decision log and open questions.
- [CLAUDE.md](CLAUDE.md): contributor conventions.

## License

TermOS is free software: you can redistribute it and/or modify it under the
terms of the GNU General Public License as published by the Free Software
Foundation, either version 3 of the License, or (at your option) any later
version. See [LICENSE](LICENSE).
