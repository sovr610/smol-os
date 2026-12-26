// SPDX-License-Identifier: GPL-3.0-or-later
//! What a provider says went wrong, as JSON or as anything else: read without
//! panicking, and shown without anything a terminal acts on.
#![no_main]

use std::time::Duration;

use libfuzzer_sys::fuzz_target;
use termos_ai::provider::errors::{LONGEST_WAIT, in_stream};
use termos_core::config::agents::{ProviderConfig, ProviderKind};

fuzz_target!(|data: &[u8]| {
    let text = String::from_utf8_lossy(data);
    let said = serde_json::from_str(&text).unwrap_or_else(|_| text.into());
    let e = in_stream(&said);
    let cfg = ProviderConfig::new(ProviderKind::OpenaiCompatible);
    let shown = e.for_user("lab", &cfg);
    assert!(!shown.chars().any(char::is_control), "{shown:?}");
    assert!(e.to_string().chars().count() < 600);
    if let Some(wait) = e.wait(Duration::from_secs(2)) {
        assert!(e.retryable() && wait <= LONGEST_WAIT);
    }
});
