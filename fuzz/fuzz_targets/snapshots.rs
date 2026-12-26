// SPDX-License-Identifier: GPL-3.0-or-later
//! What git prints for a snapshot of a checkout (D-140): its index, a tree,
//! warnings and settings, with names somebody else chose; TermOS's own
//! record of a turn, which an agent may have written; and the names in it.
//! Read without panicking; no more is kept than the limits allow, and a
//! name TermOS would write to stays in the checkout and out of `.git`.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| termos_devkit::turns::fuzz(data));
