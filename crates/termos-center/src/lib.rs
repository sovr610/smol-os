// SPDX-License-Identifier: GPL-3.0-or-later
//! # termos-center
//!
//! The command center (M10c, D-084, D-092, D-093): one window over the AI
//! side of TermOS (agent sessions, tokens and cost, tool calls and their
//! decisions, the audit chain, local models, MCP servers, CLI agents) and
//! the system (processes, sessions and panes, hardware, network, logs,
//! updates), live and over the history the journal keeps, with actions:
//! stop an agent, approve or deny its call, end a process, close or go to
//! a pane, open the related window or log.
//!
//! - [`days`], [`days_app`]: what the agents did each day (D-139), and its
//!   window.
//! - [`sampler`]: records the machine's load in the journal every minute.
//! - [`data`]: what the window shows, gathered on a thread of its own, and
//!   the history's charts and totals.
//! - [`background`]: Claude Code's sessions in the background.
//! - [`start`]: the ways to an AI agent, for who has none yet (D-153);
//!   [`start_data`]: what it offers and writes down; [`downloads`]: the
//!   download of a model, which outlives the window.
//! - [`app`]: the window; its list of agents is in `list`.

pub mod app;
pub mod background;
pub mod data;
pub mod days;
pub mod days_app;
pub mod downloads;
mod list;
pub mod sampler;
pub mod start;
pub mod start_data;
pub mod theirs;
pub mod usage;
pub mod usage_data;

pub use app::CommandCenter;
