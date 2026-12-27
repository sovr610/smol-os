// SPDX-License-Identifier: GPL-3.0-or-later
//! Opening a web or mail address on the client's machine: the server
//! sends `ServerMsg::Open` when the user Ctrl+clicks a link (M13a, D-118).
//! `tos open` and `termos mcp login` open one on the machine they run on.
//!
//! The address goes to the system's opener as one argument, never through
//! a shell: `xdg-open` on Linux and the BSDs, `open` on macOS, `explorer`
//! on Windows. An `&` in it would begin a command in `cmd`.

use std::process::{Command, Stdio};

/// The schemes a client opens; the server sends no others (file links
/// open in TermOS itself), and the client checks again.
const SCHEMES: [&str; 3] = ["http", "https", "mailto"];

/// The program that opens addresses here.
fn opener() -> &'static str {
    if cfg!(target_os = "macos") {
        "open"
    } else if cfg!(windows) {
        "explorer.exe"
    } else {
        "xdg-open"
    }
}

/// Whether this computer has that program.
pub(crate) fn is_there() -> bool {
    termos_core::programs::find(opener()).is_some()
}

/// Whether the client may open `url`.
pub(crate) fn may_open(url: &str) -> bool {
    termos_render::link::allowed(url)
        && termos_render::link::scheme(url).is_some_and(|s| SCHEMES.contains(&s.as_str()))
}

fn command(url: &str) -> Command {
    let mut cmd = Command::new(opener());
    cmd.arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd
}

/// Starts the opener on `url` and returns at once; a thread reaps it.
pub(crate) fn open(url: &str) {
    if !may_open(url) {
        tracing::warn!("not opening an address with a scheme the client does not open");
        return;
    }
    if let Err(e) = start(url) {
        tracing::warn!("{e}, to open a link");
    }
}

fn start(url: &str) -> Result<(), String> {
    let child = command(url).spawn();
    let mut child = child.map_err(|e| format!("cannot run {}: {e}", opener()))?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// Opens a page for a program in a shell of this machine, or says why the
/// user has to do it.
pub(crate) fn open_page(url: &str) -> Result<(), String> {
    let has = |name: &str| std::env::var_os(name).is_some_and(|v| !v.is_empty());
    if let Some(why) = cannot_open(url, has) {
        return Err(why.into());
    }
    start(url)
}

fn cannot_open(url: &str, has: impl Fn(&str) -> bool) -> Option<&'static str> {
    let elsewhere = cfg!(target_os = "macos") || cfg!(windows);
    if !may_open(url) {
        // Its scheme was looked at before.
        Some("the address is too long to be opened from here")
    } else if has("SSH_CONNECTION") || has("SSH_TTY") {
        // The browser would open there, if there is one.
        Some("this shell is on another computer (SSH)")
    } else if !elsewhere && !has("DISPLAY") && !has("WAYLAND_DISPLAY") {
        Some("there is no desktop with a browser here")
    } else {
        None
    }
}

/// The same, and waits until the opener is done (`tos open`).
pub(crate) fn open_and_wait(url: &str) -> std::io::Result<bool> {
    let status = command(url).status()?;
    // `explorer` gives no useful one.
    Ok(status.success() || cfg!(windows))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_web_and_mail_addresses_are_opened() {
        assert!(may_open("https://example.com/a b"));
        assert!(may_open("mailto:me@example.com"));
        assert!(!may_open("file:///etc/passwd"));
        assert!(!may_open("javascript:alert(1)"));
        assert!(!may_open("-https://x"));
        assert!(!may_open("https://x/\u{1b}"));
    }

    /// Else every link would only be copied there.
    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn the_system_has_its_opener() {
        assert!(is_there());
    }

    /// Through `cmd /C start` the rest of this would be a command.
    #[test]
    fn an_address_is_one_argument_and_no_shell_sees_it() {
        let url = "https://example.com/?a=1&calc.exe&b=%PATH%";
        let cmd = command(url);
        let program = cmd.get_program().to_string_lossy().into_owned();
        assert!(["xdg-open", "open", "explorer.exe"].contains(&program.as_str()));
        assert_eq!(cmd.get_args().collect::<Vec<_>>(), [url]);
    }

    #[test]
    fn a_page_is_opened_where_the_users_browser_is() {
        const URL: &str = "https://example.com/";
        let with = |set: &'static [&'static str]| move |name: &str| set.contains(&name);
        assert_eq!(cannot_open(URL, with(&["DISPLAY"])), None);
        assert_eq!(cannot_open(URL, with(&["WAYLAND_DISPLAY"])), None);
        let far = cannot_open(URL, with(&["DISPLAY", "SSH_CONNECTION"]));
        assert!(far.is_some_and(|w| w.contains("SSH")), "{far:?}");
        let none = cannot_open(URL, with(&[]));
        assert_eq!(
            none.is_some(),
            !cfg!(target_os = "macos") && !cfg!(windows),
            "{none:?}"
        );
        let long = format!("{URL}{}", "a".repeat(3000));
        assert!(cannot_open(&long, with(&["DISPLAY"])).is_some());
    }
}
