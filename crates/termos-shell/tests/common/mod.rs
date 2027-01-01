// SPDX-License-Identifier: GPL-3.0-or-later
//! Platform details for tests that drive a real shell in a pane: `/bin/sh`
//! on Unix, `cmd.exe` on Windows.

#![allow(dead_code, unreachable_pub)]

/// The shell panes run in tests.
pub const SHELL: &str = if cfg!(windows) { "cmd.exe" } else { "/bin/sh" };

/// The `shell = …` config line for [`SHELL`].
pub fn shell_config() -> String {
    format!("shell = {SHELL:?}\n")
}

/// Whether the shell has shown its prompt: something above the status line.
/// What is typed before that is echoed on a line of its own, and the prompt
/// comes in front of its output.
pub fn has_prompt(screen: &str) -> bool {
    let lines: Vec<&str> = screen.trim_end().lines().collect();
    let above = lines.len().saturating_sub(1);
    lines[..above].iter().any(|l| !l.trim().is_empty())
}

/// Environment for test panes. On Windows it makes cmd's prompt `$ `, so
/// prompt checks (a line ending in `$` or `#`) work on every platform.
pub fn pane_env() -> Vec<(String, String)> {
    if cfg!(windows) {
        vec![("PROMPT".into(), "$$$S".into())]
    } else {
        Vec::new()
    }
}

/// An `echo` that prints `a` and `b` joined, while the command line itself
/// does not contain the joined word (so tests can tell output from the
/// echoed command).
pub fn echo_split(a: &str, b: &str) -> String {
    if cfg!(windows) {
        format!("echo {a}^{b}")
    } else {
        format!("echo {a}''{b}")
    }
}

/// A command printing `line1` to `line{n}`, one per line.
pub fn print_lines(n: u32) -> String {
    if cfg!(windows) {
        format!("for /L %i in (1,1,{n}) do @echo line%i")
    } else {
        let list: Vec<String> = (1..=n).map(|i| i.to_string()).collect();
        format!("for i in {}; do echo line$i; done", list.join(" "))
    }
}

/// The interpreter for the Python test plugin.
pub const PYTHON: &str = if cfg!(windows) { "python" } else { "python3" };

/// `name`'s path when installed. A bash before 4.4 (macOS's own is 3.2) does
/// not count: it does not say when a command starts. CI names the shells that
/// must be here (`TERMOS_REQUIRE_SHELLS=bash,zsh,fish`): there a missing one
/// fails.
#[cfg(unix)]
pub fn installed(name: &str) -> Option<std::path::PathBuf> {
    let found = std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
        .filter(|p| name != "bash" || marks_starts(p));
    let required = std::env::var("TERMOS_REQUIRE_SHELLS")
        .is_ok_and(|v| v.split(',').any(|s| s.trim() == name));
    assert!(
        found.is_some() || !required,
        "{name} must be installed here (bash: 4.4 or later)"
    );
    if found.is_none() {
        eprintln!("skipped: no {name} here (bash: 4.4 or later)");
    }
    found
}

/// Whether this bash knows `PS0`, which marks where the output starts.
#[cfg(unix)]
fn marks_starts(bash: &std::path::Path) -> bool {
    let old = "exit $((BASH_VERSINFO[0] * 100 + BASH_VERSINFO[1] < 404))";
    std::process::Command::new(bash)
        .args(["-c", old])
        .status()
        .is_ok_and(|s| s.success())
}
