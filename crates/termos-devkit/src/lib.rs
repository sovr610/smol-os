// SPDX-License-Identifier: GPL-3.0-or-later
//! # termos-devkit
//!
//! The developer environment (ARCHITECTURE.md §10, D-053):
//! - [`mise`]: finding mise, or fetching a pinned, checksummed one;
//! - [`langs`]: the languages TermOS sets up, with their language servers
//!   and debuggers;
//! - [`lang`]: `termos lang install|use|list|remove` over mise;
//! - [`check`]: `termos lang check`, a language from install to debugger;
//! - [`editor`]: TermOS's Neovim and Helix, with the installed servers
//!   and debuggers;
//! - [`templates`]: `termos create <template> [dir]`;
//! - [`tasks`]: build, run and test for a project;
//! - [`checks`]: which of those are its checks, what came of them, and what
//!   is remembered of them (D-140);
//! - [`accounts`], [`cli_agents`], [`conversations`]: Claude Code and
//!   Codex CLI, their accounts and conversations (D-095, D-097);
//! - [`codex_local`]: Codex CLI on a model on this computer (D-160);
//! - [`antigravity`]: Google's Antigravity CLI, which only the user drives
//!   (D-156);
//! - [`talks`]: what those conversations were about, by title and folder,
//!   read from the CLIs' logs when asked;
//! - [`skills`]: TermOS's skills for the coding CLIs (D-098);
//! - [`devroot`]: the dev rootfs, Debian 13 entered without root (D-110);
//! - [`packages`], [`packages_app`]: packages from mise, the dev rootfs,
//!   the host and Podman, and the package manager app (D-110);
//! - [`leaks`]: credentials in what an agent would commit (D-131);
//! - [`trust`]: what a repository would run by itself, and the question
//!   before it does (D-131);
//! - [`worktrees`]: a git worktree per task, with its ports and setup
//!   (D-114);
//! - [`checkout`], [`changes`], [`order`], [`marks`], [`review_app`]: what
//!   changed in a worktree or any git folder, the order files are read in,
//!   which are read, and the window that shows them (D-114, D-139);
//! - [`snapshots`], [`turns`]: a checkout's files as they are at a moment,
//!   and an agent's turns between two of them, which can be undone (D-140);
//! - [`turns_app`]: the window that undoes them;
//! - [`check_words`]: what is said of a project's [`checks`] (D-141);
//! - [`forge`], [`follow`], [`follow_words`]: pull requests on GitHub and
//!   GitLab through `gh` and `glab`, how their checks and comments stand, and
//!   what is said of them (D-157).

pub mod accounts;
pub mod antigravity;
pub mod changes;
pub mod check;
pub mod check_words;
pub mod checkout;
pub mod checks;
pub mod claude_lsp;
pub mod cli_agents;
pub mod codex_local;
pub mod conversations;
pub mod devroot;
pub mod editor;
pub mod follow;
pub mod follow_words;
pub mod forge;
pub mod lang;
pub mod langs;
pub mod leaks;
pub mod lock;
pub mod marks;
pub mod mise;
pub mod order;
pub mod packages;
pub mod packages_app;
mod place;
pub mod review_app;
pub mod run;
pub mod skills;
pub mod snapshots;
pub mod talks;
pub mod tasks;
pub mod templates;
pub mod trust;
pub mod turns;
pub mod turns_app;
pub mod worktrees;
