// SPDX-License-Identifier: GPL-3.0-or-later
//! Names of hosts, in the user's lists and as programs ask for them (D-168).
//! Nothing panics, what is written reads the same again, and what the system
//! would take for an address is never a name.
#![no_main]

use std::net::Ipv4Addr;

use libfuzzer_sys::fuzz_target;
use termos_core::hosts::{Host, HostRule, Target};

fuzz_target!(|data: &[u8]| {
    let text = String::from_utf8_lossy(data);
    if let Ok(rule) = HostRule::parse(&text) {
        assert_eq!(HostRule::parse(&rule.to_string()), Ok(rule.clone()));
        if let Some(to) = rule.target() {
            assert!(rule.covers(&to));
        }
    }
    if let Ok(to) = Target::of_authority(&text, Some(443)) {
        assert_eq!(Host::parse(&to.host.to_string()), Ok(to.host.clone()));
        if let Host::Name(n) = &to.host {
            assert!(n.len() <= 253 && n.parse::<Ipv4Addr>().is_err());
            let last = n.rsplit('.').next().unwrap_or_default();
            assert!(!last.starts_with("0x") && last.parse::<u128>().is_err());
        }
    }
    let _ = Target::of_url(&text);
});
