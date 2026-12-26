// SPDX-License-Identifier: GPL-3.0-or-later
//! The terminal TermOS runs in, as programs in its panes would see it
//! through the environment (D-132).
//!
//! A terminal names itself in variables, and programs believe them: inside
//! tmux they wrap sequences for it, or ask it instead of the terminal they
//! are in. In a pane that terminal is TermOS, so what the outer one set is
//! taken out.

/// `TERM_PROGRAM` in every pane.
pub const PROGRAM: &str = "TermOS";

/// Whether the outer terminal (or a program TermOS was started from) set
/// `name` about itself.
pub fn is_about_it(name: &str) -> bool {
    const NAMES: &[&str] = &[
        "TERM_PROGRAM",
        "TERM_PROGRAM_VERSION",
        "TERM_SESSION_ID",
        "TMUX",
        "TMUX_PANE",
        "STY",
        "WINDOW",
        "LC_TERMINAL",
        "LC_TERMINAL_VERSION",
        "VTE_VERSION",
        "WT_SESSION",
        "WT_PROFILE_ID",
        "KONSOLE_VERSION",
        "TERMINAL_EMULATOR",
        "ALACRITTY_WINDOW_ID",
        "ALACRITTY_SOCKET",
        "ALACRITTY_LOG",
        // Set by Claude Code for its commands: one started in a pane would
        // take itself for a child of it, and its conversation would not be
        // listed or continued.
        "CLAUDECODE",
        "CLAUDE_CODE_ENTRYPOINT",
        "CLAUDE_CODE_CHILD_SESSION",
        "CLAUDE_CODE_SESSION_ID",
        "CLAUDE_CODE_SESSION_ATTENDED",
        "CLAUDE_CODE_SESSION_KIND",
        "CLAUDE_JOB_DIR",
        "CLAUDE_PID",
    ];
    const FAMILIES: &[&str] = &[
        "ITERM_",
        "KITTY_",
        "WEZTERM_",
        "GHOSTTY_",
        "ZELLIJ",
        "KONSOLE_DBUS_",
    ];
    NAMES.contains(&name) || FAMILIES.iter().any(|f| name.starts_with(f))
}

/// Those in this process's environment.
pub fn inherited() -> Vec<String> {
    std::env::vars_os()
        .filter_map(|(k, _)| k.into_string().ok())
        .filter(|k| is_about_it(k))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_what_describes_the_terminal() {
        for name in [
            "TMUX",
            "TERM_PROGRAM",
            "ITERM_SESSION_ID",
            "KITTY_WINDOW_ID",
            "ZELLIJ_SESSION_NAME",
            "GHOSTTY_RESOURCES_DIR",
            "CLAUDECODE",
            "CLAUDE_JOB_DIR",
            "CLAUDE_CODE_CHILD_SESSION",
            "CLAUDE_CODE_SESSION_ID",
        ] {
            assert!(is_about_it(name), "{name}");
        }
        for name in [
            "TERM",
            "COLORTERM",
            "PATH",
            "TERMOS_PANE",
            "CLAUDE_CONFIG_DIR",
            "WINDOWID",
            "TMUX_TMPDIR",
        ] {
            assert!(!is_about_it(name), "{name}");
        }
    }
}
