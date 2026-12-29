// SPDX-License-Identifier: GPL-3.0-or-later
//! The hosts that each CLI needs, from its maker. Only on the web's ports.

/// One CLI's.
#[derive(Debug, Clone, Copy)]
pub struct List {
    /// Without these it does not work.
    pub needs: &'static [&'static str],
    /// Telemetry and update checks: refused without a word about each.
    pub quiet: &'static [&'static str],
}

/// "Network access requirements" in Anthropic's
/// <https://code.claude.com/docs/en/network-config>, read on 2026-12-28.
///
/// `github.com` and `registry.npmjs.org` are named there, too, for plugins.
/// They are not here: anybody can put data there, and in the sandbox plugins
/// are read-only.
pub const CLAUDE: List = List {
    needs: &[
        "api.anthropic.com",
        // Every kind of sign-in is renewed there.
        "platform.claude.com",
        "claude.ai",
        // The connectors of the user's account.
        "mcp-proxy.anthropic.com",
    ],
    quiet: &[
        "http-intake.logs.us5.datadoghq.com",
        "browser-intake-us5-datadoghq.com",
        "downloads.claude.ai",
        "storage.googleapis.com",
        "api.github.com",
        "raw.githubusercontent.com",
    ],
};

impl List {
    pub fn needs(&self, to: &termos_core::hosts::Target) -> bool {
        on_the_web(self.needs, to)
    }

    pub fn is_quiet(&self, to: &termos_core::hosts::Target) -> bool {
        on_the_web(self.quiet, to)
    }
}

fn on_the_web(names: &[&str], to: &termos_core::hosts::Target) -> bool {
    use termos_core::hosts::Host;
    matches!(to.port, 80 | 443) && matches!(&to.host, Host::Name(n) if names.contains(&n.as_str()))
}

#[cfg(test)]
mod tests {
    use termos_core::hosts::{Host, Target};

    use super::*;

    #[test]
    fn the_lists_are_names_in_their_one_form() {
        for name in CLAUDE.needs.iter().chain(CLAUDE.quiet) {
            assert_eq!(Host::parse(name), Ok(Host::Name((*name).into())), "{name}");
        }
        let to = |host: &str, port| Target::parse(host, port).expect("a host");
        assert!(CLAUDE.needs(&to("API.anthropic.com.", 443)));
        assert!(!CLAUDE.needs(&to("api.anthropic.com", 22)));
        assert!(!CLAUDE.needs(&to("x.api.anthropic.com", 443)));
        assert!(CLAUDE.is_quiet(&to("api.github.com", 443)));
    }
}
