// SPDX-License-Identifier: GPL-3.0-or-later
//! # termos-harness
//!
//! The coding harness (M11c, D-096, D-099, D-100): one window that turns a
//! goal into a plan of typed tasks, routes each task to the backend that
//! suits it (Claude Code or Codex CLI headless under the user's
//! subscriptions, or an API model through TermOS's own agent) and runs
//! them: tasks that change files one after another, read-only ones
//! alongside. Every hand-off is shown and audited.
//!
//! - [`plan`]: what the planner is asked, and reading its answer;
//! - [`queue`]: the plans of this computer, and whose turn it is;
//! - [`route`]: backends, tiers and the order they are tried in;
//! - [`events`]: what headless Claude Code and Codex CLI print;
//! - [`backends`]: running one task on one backend;
//! - [`checks`]: running the project's checks in the sandbox (D-140);
//! - [`claude_sandbox`]: the sandbox Claude Code runs a task's commands in;
//! - [`claude_box`]: TermOS's own around all of Claude Code (D-159);
//! - [`line`]: the user's messages to a task at work, and its questions;
//! - [`live`]: what is said to a CLI while it works (D-176);
//! - [`asks`]: how Claude Code's questions come out of its sandbox;
//! - [`wants`]: what a tool of a CLI would do, for a person to judge;
//! - [`helper`]: a task that an agent in a window hands to another CLI;
//! - [`kept`]: plans as files, which outlive their window and a restart;
//! - [`left`]: agents that outlived TermOS, and their end;
//! - [`own_code`]: what in a CLI's folder runs later, and whether a program in
//!   the sandbox changed it (D-166);
//! - [`runner`]: the [`runner::Harness`]: planning, approval and the run;
//! - [`when`]: the times a user writes for a plan;
//! - [`app`]: its window;
//! - [`plans_app`]: the window with all plans.

pub mod app;
pub mod asks;
pub mod backends;
pub mod checks;
pub mod claude_box;
pub mod claude_sandbox;
pub mod events;
pub mod helper;
pub mod kept;
pub mod left;
pub mod line;
pub mod live;
pub mod own_code;
pub mod plan;
pub mod plans_app;
pub mod queue;
pub mod route;
pub mod runner;
pub mod wants;
pub mod when;
