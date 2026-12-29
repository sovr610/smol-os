// SPDX-License-Identifier: GPL-3.0-or-later
//! The hosts that each CLI needs, from its maker. Only on the web's ports.

/// One CLI's.
#[derive(Debug, Clone, Copy)]
pub struct List {
    /// Without these it does not work.
    pub needs: &'static [&'static str],
    /// Telemetry and update checks: refused without a word about each, and
    /// without a question. `*.` stands for all that is below.
    pub quiet: &'static [&'static str],
    /// Asked for by itself at each start, and what for, though it works
    /// without. Other things go there, too, so the user is asked, and told that.
    pub at_start: &'static [(&'static str, &'static str)],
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
    // Seen at 2.1.352 on GitHub's machines (window-wall.py): its marketplace.
    at_start: &[("github.com", "new plugins")],
};

/// From Codex's source at 0.180.0, read on 2026-12-28; its maker has no list.
/// Where it sends a file is said by its server, so that is asked for.
pub const CODEX: List = List {
    needs: &[
        // With a plan, and with a key.
        "chatgpt.com",
        "api.openai.com",
        "auth.openai.com",
    ],
    quiet: &[
        "ab.chatgpt.com",
        "*.ingest.us.sentry.io",
        "api.github.com",
        "raw.githubusercontent.com",
    ],
    // `git ls-remote` of openai/plugins (core-plugins/src/startup_sync.rs).
    at_start: &[("github.com", "new plugins")],
};

/// From Gemini CLI's source at 0.74.1, read on 2026-12-28; its maker has no
/// list. Not `www.googleapis.com`, which it asks after a new sign-in: anybody
/// can put data there.
pub const GEMINI: List = List {
    needs: &[
        // With a Google account, with a key, and with Vertex AI.
        "cloudcode-pa.googleapis.com",
        "generativelanguage.googleapis.com",
        "aiplatform.googleapis.com",
        "oauth2.googleapis.com",
    ],
    quiet: &["play.googleapis.com"],
    // `checkForUpdates` (packages/cli/src/ui/utils/updateCheck.ts).
    at_start: &[("registry.npmjs.org", "a newer version")],
};

/// Of a CLI that TermOS knows nothing of.
pub const NOTHING: List = List {
    needs: &[],
    quiet: &[],
    at_start: &[],
};

impl List {
    pub fn needs(&self, to: &termos_core::hosts::Target) -> bool {
        on_the_web(self.needs, to)
    }

    pub fn is_quiet(&self, to: &termos_core::hosts::Target) -> bool {
        on_the_web(self.quiet, to)
    }

    /// What it looks for there by itself.
    pub fn looks_for(&self, to: &termos_core::hosts::Target) -> Option<&'static str> {
        let mut all = self.at_start.iter();
        all.find_map(|(name, what)| on_the_web(&[*name], to).then_some(*what))
    }
}

fn on_the_web(names: &[&str], to: &termos_core::hosts::Target) -> bool {
    use termos_core::hosts::Host;
    let Host::Name(name) = &to.host else {
        return false;
    };
    let is = |known: &&str| match known.strip_prefix('*') {
        Some(end) => name.ends_with(end),
        None => name == known,
    };
    matches!(to.port, 80 | 443) && names.iter().any(is)
}

#[cfg(test)]
mod tests {
    use termos_core::hosts::{Host, Target};

    use super::*;

    #[test]
    fn the_lists_are_names_in_their_one_form() {
        for list in [CLAUDE, CODEX, GEMINI] {
            for name in list.needs.iter().chain(list.quiet) {
                let name = name.strip_prefix("*.").unwrap_or(name);
                assert_eq!(Host::parse(name), Ok(Host::Name(name.into())), "{name}");
            }
        }
        let to = |host: &str, port| Target::parse(host, port).expect("a host");
        assert!(CLAUDE.needs(&to("API.anthropic.com.", 443)));
        assert!(!CLAUDE.needs(&to("api.anthropic.com", 22)));
        assert!(!CLAUDE.needs(&to("x.api.anthropic.com", 443)));
        assert!(CLAUDE.is_quiet(&to("api.github.com", 443)));
        assert!(CODEX.is_quiet(&to("o1.ingest.us.sentry.io", 443)));
        assert!(!CODEX.is_quiet(&to("xingest.us.sentry.io", 443)));
        for list in [CLAUDE, CODEX] {
            assert!(list.looks_for(&to("github.com", 443)).is_some());
        }
        assert_eq!(CODEX.looks_for(&to("github.com", 22)), None);
        assert_eq!(CODEX.looks_for(&to("x.github.com", 443)), None);
        assert!(!NOTHING.needs(&to("api.openai.com", 443)));
    }
}
