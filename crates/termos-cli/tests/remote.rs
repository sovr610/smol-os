// SPDX-License-Identifier: GPL-3.0-or-later
//! `termos remote` with the real binary (D-184): the other computer is another
//! home folder here, and `ssh` a stand-in that runs the command in it.
#![cfg(unix)]

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use common::{Env, Termos};

const T: Duration = Duration::from_secs(30);

/// A folder that is the other computer, and a folder with an `ssh` to it.
struct Other {
    dir: tempfile::TempDir,
}

impl Other {
    /// Without TermOS: `termos` is not in its `PATH`.
    fn bare() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let at = |n: &str| dir.path().join(n);
        for d in ["ssh-bin", "home/.config/termos", "run", "usr-bin"] {
            std::fs::create_dir_all(at(d)).expect("mkdir");
        }
        std::fs::write(
            at("home/.config/termos/config.toml"),
            "[tutorial]\nshow-on-first-run = false\n[status]\nclock = false\n[ui]\nanimations = false\nstart = \"terminal\"\nsplash = false\n",
        )
        .expect("config");
        // What it is called with is kept; `away` is a network that is down.
        common::write_script(
            &at("ssh-bin/ssh"),
            &format!(
                r#"#!/bin/sh
D='{d}'
printf '%s\n' "$*" >> "$D/calls"
if [ -e "$D/away" ]; then echo "ssh: connect to host box: Network is unreachable" >&2; exit 255; fi
for last; do :; done
echo "a word from the shell's own files"
echo $$ > "$D/pid"
unset TERMOS TERMOS_PANE XDG_CONFIG_HOME XDG_STATE_HOME XDG_DATA_HOME TMPDIR
export HOME="$D/home" XDG_RUNTIME_DIR="$D/run" PATH=/usr/bin:/bin SHELL=/bin/sh PS1='there$ '
exec sh -c "$last"
"#,
                d = dir.path().display()
            ),
        );
        Self { dir }
    }

    fn new() -> Self {
        let other = Self::bare();
        let bin = other.at("home/.local/bin");
        std::fs::create_dir_all(&bin).expect("mkdir");
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_termos"), bin.join("termos"))
            .expect("termos");
        other
    }

    fn at(&self, n: &str) -> PathBuf {
        self.dir.path().join(n)
    }

    /// This computer, with the way to the other one.
    fn here(&self) -> Arc<Env> {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let all = std::iter::once(self.at("ssh-bin")).chain(std::env::split_paths(&path));
        let path = std::env::join_paths(all).expect("PATH");
        Env::with_vars("", vec![("PATH", path.into())])
    }

    fn calls(&self) -> Vec<String> {
        let all = std::fs::read_to_string(self.at("calls")).unwrap_or_default();
        all.lines().map(str::to_owned).collect()
    }

    /// The connection breaks: `ssh` is gone at once.
    fn cut(&self) {
        let pid = std::fs::read_to_string(self.at("pid")).expect("pid");
        let killed = std::process::Command::new("kill")
            .args(["-9", pid.trim()])
            .status();
        assert!(killed.expect("kill").success());
    }

    fn termos(&self, args: &[&str]) -> std::process::Output {
        std::process::Command::new(env!("CARGO_BIN_EXE_termos"))
            .args(args)
            .env_clear()
            .env("HOME", self.at("home"))
            .env("XDG_RUNTIME_DIR", self.at("run"))
            .env("PATH", "/usr/bin:/bin")
            .output()
            .expect("termos")
    }
}

impl Drop for Other {
    fn drop(&mut self) {
        let _ = self.termos(&["kill-server"]);
    }
}

fn is_prompt(s: &str) -> bool {
    // macOS's `sh` has a prompt of its own.
    s.lines().any(|l| l.trim_end().ends_with('$'))
}

#[test]
fn a_session_there_goes_on_when_the_connection_breaks() {
    let other = Other::new();
    let t = Termos::spawn(other.here(), &["remote", "box"]);
    t.wait_for("the prompt there", T, is_prompt);
    t.send(b"echo kept-$HOME\r");
    let home = other.at("home").display().to_string();
    let said = format!("kept-{}", &home[..20]);
    t.wait_for("its home folder", T, |s| s.contains(&said));
    // The user's own ssh, with nothing that could ask in the way.
    let first = other.calls()[0].clone();
    assert!(first.contains("-- box "), "{first}");
    assert!(!first.contains("BatchMode"), "{first}");

    // Away, then back: the same session, drawn anew.
    std::fs::write(other.at("away"), "").expect("away");
    other.cut();
    t.wait_for("the notice", T, |s| s.contains("The connection was lost"));
    t.wait_for("why", T, |s| s.contains("Network is unreachable"));
    // What is typed meanwhile goes nowhere.
    t.send(b"echo lost-words\r");
    std::fs::remove_file(other.at("away")).expect("back");
    t.wait_for("the session again", T, |s| {
        s.contains(&said) && !s.contains("The connection was lost")
    });
    assert!(
        other
            .calls()
            .last()
            .expect("a call")
            .contains("BatchMode=yes")
    );
    t.send(b"echo and-goes-on\r");
    t.wait_for("more", T, |s| s.matches("and-goes-on").count() >= 2);
    assert!(!t.screen().contains("lost-words"), "{}", t.screen());
    let sessions = String::from_utf8_lossy(&other.termos(&["ls"]).stdout).into_owned();
    assert_eq!(sessions.lines().count(), 1, "{sessions}");

    // Detached, it goes on there, and this ends.
    t.send(b"\x02d");
    t.wait_for("the end", T, |s| s.contains("[detached (from session"));
}

#[test]
fn the_user_can_give_the_connection_up() {
    let other = Other::new();
    let t = Termos::spawn(other.here(), &["remote", "box"]);
    t.wait_for("the prompt there", T, is_prompt);
    std::fs::write(other.at("away"), "").expect("away");
    other.cut();
    t.wait_for("the notice", T, |s| s.contains("Ctrl+C leaves"));
    t.send(b"\x03");
    t.wait_for("the end", T, |s| {
        s.contains("[exited: the connection was lost]")
    });
}

#[test]
fn where_there_is_no_termos_it_says_so_and_can_be_put_there() {
    let other = Other::bare();
    let here = other.here();
    let t = Termos::spawn(Arc::clone(&here), &["remote", "box"]);
    t.wait_for("why not", T, |s| {
        s.contains("TermOS is not installed on box") && s.contains("--install")
    });
    let there = other.at("home/.local/bin/termos");
    // Not without a yes.
    let t = Termos::spawn(Arc::clone(&here), &["remote", "--install", "box"]);
    t.wait_for("the question", T, |s| s.contains("[y/N]"));
    t.send(b"\r");
    t.wait_for("no", T, |s| s.contains("nothing was changed"));
    assert!(!Path::new(&there).exists());
    let t = Termos::spawn(here, &["remote", "--install", "box"]);
    t.wait_for("the question", T, |s| s.contains("[y/N]"));
    t.send(b"y\r");
    t.wait_for("the prompt there", T, is_prompt);
    assert!(there.exists());
    assert!(!other.at("home/.local/bin/.termos-new").exists());
}

#[test]
fn a_host_is_never_an_option() {
    let other = Other::new();
    for bad in ["-oProxyCommand=touch x", "a b", ""] {
        let t = Termos::spawn(other.here(), &["remote", "--", bad]);
        t.wait_for("a refusal", T, |s| s.contains("is not a host"));
    }
    assert!(other.calls().is_empty());
}
