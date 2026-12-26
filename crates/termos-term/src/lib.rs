// SPDX-License-Identifier: GPL-3.0-or-later
//! # termos-term
//!
//! Terminal panes: programs on pseudo-terminals, emulated so their output
//! can be composited into the desktop.
//!
//! - [`pty`]: spawning, resizing and talking to a child on a PTY
//!   (DECISIONS.md D-025).
//! - [`vt`]: the [`vt::VtBackend`] trait and its `alacritty_terminal`
//!   implementation (D-008).
//! - [`input`]: encoding keys, mouse, paste and focus for the child.
//! - [`blocks`] and [`signals`]: command blocks from shells' OSC 133
//!   marks and programs' notifications (D-116).
//! - [`program_status`]: what programs say they are doing (OSC 7501).
//! - [`links`]: links, paths, hashes and addresses found in the text in
//!   view (M13a, D-118).
//!
//! The VT input path is fuzzed by `fuzz/fuzz_targets/vt_advance.rs`.

pub mod blocks;
#[cfg(unix)]
mod ending;
pub mod graphics;
pub mod input;
pub mod intercept;
mod kbguard;
pub mod links;
pub mod program_status;
pub mod pty;
pub mod signals;
pub mod vt;

pub use pty::{PtyEvent, PtyPane, SpawnSpec};
pub use vt::{AlacrittyVt, VtBackend, VtEvent, VtModes};
