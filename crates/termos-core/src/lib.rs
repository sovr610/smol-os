// SPDX-License-Identifier: GPL-3.0-or-later
//! # termos-core
//!
//! Shared foundations for the TermOS server and its frontends:
//!
//! - [`ids`]: identifiers such as [`ids::PaneId`].
//! - [`input`]: transport-neutral key/mouse events and tmux key notation.
//! - [`proto`]: the messages between server and frontends.
//! - [`wire`]: the session-socket format: handshake, length-prefixed
//!   postcard frames, JSON-RPC 2.0.
//! - [`transport`]: the channel pair a frontend and the server talk over,
//!   in-process or bridged to the socket, and control calls.
//! - [`config`] and [`watch`]: `config.toml` with precise errors and hot
//!   reload. [`config_edit`]: changing it from a window.
//! - [`local`]: local IPC endpoints (Unix sockets, Windows named pipes)
//!   with peer identity.
//! - [`hosts`]: names of hosts, in lists and as programs ask for them.
//! - [`paths`]: XDG directories. [`log`]: file logging.
//! - [`outer_terminal`]: what the terminal around TermOS says of itself.
//! - [`redact`]: keeping secrets out of logs, records and commits.
//! - [`trust`]: which repositories may run their own commands. [`git`]:
//!   looking at one that may not. [`project`]: whose settings count.
//!   [`rules`]: what a project tells agents. [`skills`]: instructions for
//!   some task, from the project or the user. [`for_models`]: what others
//!   wrote, before a model reads it.
//! - [`agents`]: every agent at work, in one list: who writes it, who shows
//!   it, and how a person's answer finds its question.
//! - [`status`]: the words in which a program says what it is doing.
//! - [`app`]: the in-process [`app::App`] trait for windows drawn by Rust
//!   code with ratatui widgets.
//! - [`layouts`], [`snippets`], [`ssh_config`] and [`cast`]: layout files,
//!   saved commands, the SSH hosts the menus offer and pane recordings
//!   (D-120).
//!
//! The server event loop lives with the desktop state in `termos-shell`;
//! see `ARCHITECTURE.md` §3 and §7.

pub mod agents;
pub mod app;
pub mod cast;
pub mod clipboard;
pub mod config;
pub mod config_edit;
pub mod container;
pub mod for_models;
pub mod git;
pub mod hosts;
pub mod ids;
pub mod input;
#[cfg(windows)]
pub mod job;
pub mod journal;
pub mod layouts;
pub mod local;
pub mod log;
pub mod models_endpoint;
pub mod outer_terminal;
pub mod paths;
pub mod programs;
pub mod project;
pub mod proto;
pub mod redact;
pub mod rules;
pub mod runs;
pub mod secret_env;
pub mod skills;
pub mod snippets;
pub mod ssh_config;
pub mod status;
pub mod timezones;
pub mod transport;
pub mod trust;
pub mod turns;
pub mod watch;
pub mod widgets;
pub mod wire;
