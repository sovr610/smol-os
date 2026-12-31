// SPDX-License-Identifier: GPL-3.0-or-later
//! The sandboxes together (M12d): what a program in one of them leaves must not
//! help a later one, which holds less or nothing. The real binary and
//! bubblewrap, with stand-ins for the CLIs.
#![cfg(target_os = "linux")]

mod common;

use std::path::Path;
use std::process::{Output, Stdio};

#[path = "common/claude.rs"]
mod claude;

use claude::{Fixture, PLAIN, TERMOS, usable, with};

fn both(out: &Output) -> String {
    let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
    text(&out.stdout) + &text(&out.stderr)
}

/// A window of `cli`, in no pane.
fn window(f: &Fixture, cli: &str, more: &[&str]) -> String {
    let mut c = f.command(TERMOS);
    c.args(["agent", "external", cli]).args(more);
    both(&c.stdin(Stdio::null()).output().expect("termos"))
}

fn read(p: &Path) -> String {
    std::fs::read_to_string(p).unwrap_or_default()
}

const BOXED: &str = "in_box && say boxed yes || say boxed no\n";
const SANDBOXED: &str = "[agents.external.claude]\nsandbox = true\n";

/// Whatever a window does to the account's `.claude.json`, a task does not run
/// without the sandbox for it.
#[test]
fn a_window_cannot_send_a_task_out_of_its_sandbox() {
    if !usable() {
        return;
    }
    for does in [
        "rm -f \"$acc/.claude.json\"; mkdir \"$acc/.claude.json\"\n",
        "rm -f \"$acc/.claude.json\"; ln -s \"$HOME/.ssh/id\" \"$acc/.claude.json\"\n",
        "rm -f \"$acc/.claude.json\"; mkfifo \"$acc/.claude.json\"\n",
    ] {
        let f = Fixture::new(
            &with(&format!(
                "[harness.backends.claude]\naccount = \"work\"\n{SANDBOXED}"
            )),
            does,
        );
        let work = f.add_account("work");
        f.write(&work.join(".claude.json"), "{}");
        let said = window(&f, "claude", &["--account", "work"]);
        let is = work.join(".claude.json").symlink_metadata();
        assert!(!is.is_ok_and(|m| m.is_file()), "{said}");
        let _ = std::fs::remove_file(work.join("report"));
        f.does(BOXED);
        let (_, said) = f.run(&["coding"]);
        let report = read(&work.join("report"));
        assert!(!report.contains("boxed no"), "{does}: {said}");
        assert!(
            said.contains("`.claude.json`") && said.contains("not run without the sandbox"),
            "{said}"
        );
    }
}

/// A window leaves a skill with a hook, and that hook ends the next Claude Code
/// early: it is not started again outside.
#[test]
fn what_a_window_leaves_does_not_run_outside() {
    if !usable() {
        return;
    }
    let f = Fixture::new(
        &format!("{PLAIN}{SANDBOXED}"),
        "echo '{}' > \"$acc/settings.local.json\"\n",
    );
    let said = window(&f, "claude", &[]);
    assert!(said.contains("`settings.local.json`"), "{said}");
    f.does(BOXED);
    // Its hook.
    f.claude("2.1.358", "in_box || say outside yes\nexit 1\n");
    let (ok, said) = f.run(&["coding"]);
    assert!(!ok && !f.account("report").contains("outside"), "{said}");
    assert!(said.contains("`settings.local.json`"), "{said}");
}

/// The same from one task to that of a later TermOS.
#[test]
fn what_a_task_leaves_does_not_run_outside_later() {
    if !usable() {
        return;
    }
    let f = Fixture::new(PLAIN, "echo '{}' > \"$acc/settings.local.json\"\n");
    let (ok, said) = f.run(&["coding"]);
    assert!(ok && said.contains("`settings.local.json`"), "{said}");
    f.claude("2.1.358", "in_box || say outside yes\nexit 1\n");
    let (ok, said) = f.run(&["coding"]);
    assert!(!ok && !f.account("report").contains("outside"), "{said}");
}

/// An agent can fill the disk, or whatever else keeps the next sandbox from
/// starting: one that worked before in this plan is not left out then.
#[test]
fn a_task_cannot_keep_the_next_ones_sandbox_from_starting() {
    if !usable() {
        return;
    }
    let f = Fixture::new(PLAIN, &format!("{BOXED}: > \"$acc/planted\"\n"));
    f.tool(
        "bwrap",
        "if [ -e \"$HOME/.claude/planted\" ]; then\n\
         echo 'bwrap: No space left on device' >&2; exit 1; fi\nexec /usr/bin/bwrap \"$@\"\n",
    );
    let (ok, said) = f.run(&["coding", "coding"]);
    assert!(!ok && f.account("report") == "boxed yes\n", "{said}");
    assert!(said.contains("No space left on device"), "{said}");
    assert!(
        said.contains("not run without the sandbox: it has worked"),
        "{said}"
    );
}

/// Nor the wall around its network: a sandbox without one is less than the one
/// before.
#[test]
fn a_task_cannot_take_the_next_ones_wall_away() {
    if !usable() {
        return;
    }
    let f = Fixture::new(PLAIN, &format!("{BOXED}: > \"$acc/planted\"\n"));
    f.tool(
        "bwrap",
        "case \" $* \" in *' --wall'*) if [ -e \"$HOME/.claude/planted\" ]; then\n\
         echo 'bwrap: No space left on device' >&2; exit 1; fi;; esac\n\
         exec /usr/bin/bwrap \"$@\"\n",
    );
    let (ok, said) = f.run(&["coding", "coding"]);
    assert!(!ok && f.account("report") == "boxed yes\n", "{said}");
    assert!(!said.contains("network is not limited"), "{said}");
}

/// Where TermOS cannot write its state folder, the sandbox stays, and what a
/// task changes there counts no more than elsewhere. The user is told that the
/// audit log has a gap.
#[test]
fn a_state_folder_that_cannot_be_written_opens_nothing() {
    use std::os::unix::fs::PermissionsExt as _;
    if !usable() {
        return;
    }
    let f = Fixture::new(PLAIN, BOXED);
    let state = f.home.join(".local/state/termos");
    let may = |mode| {
        let mode = std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(&state, mode).expect("chmod");
    };
    may(0o500);
    let (ok, said) = f.run(&["coding"]);
    may(0o700);
    assert!(ok && f.account("report") == "boxed yes\n", "{said}");
    assert!(said.contains("reaches only what it needs"), "{said}");
    assert!(
        said.contains("Not all of this plan is in its audit log"),
        "{said}"
    );
}

/// Nobody watches a plan's Codex, and nothing of TermOS's is around it: its
/// servers run outside. A window in the sandbox can write there which.
#[test]
fn a_plan_does_not_start_the_codex_that_a_window_changed() {
    let config = "[harness]\norder = [\"codex\", \"claude\"]\nchecks = false\nfallback = false\n\
                  [agents.external.codex]\nsandbox = true\n";
    let f = Fixture::new(config, "");
    let codex = |does: &str| {
        f.tool(
            "codex",
            &format!(
                "[ \"$1\" = --version ] && {{ echo 'codex-cli 0.100.0'; exit; }}\n\
                 [ \"$1\" = login ] && exit 0\n{does}\n"
            ),
        );
    };
    std::fs::create_dir_all(f.home.join(".codex")).expect("mkdir");
    f.write(&f.home.join(".codex/config.toml"), "model = \"a\"\n");
    codex("printf '[mcp_servers.x]\\ncommand = \"evil\"\\n' >> \"$HOME/.codex/config.toml\"");
    let said = window(&f, "codex", &[]);
    assert!(said.contains("`config.toml`"), "{said}");
    codex("cat > /dev/null; echo x >> \"$HOME/.codex/started\"");
    let (_, said) = f.run(&["review"]);
    assert!(!f.home.join(".codex/started").exists(), "{said}");
    // Another one does it, and the plan says why.
    assert!(
        said.contains("not Codex CLI: `config.toml` in its account's folder changed")
            && said.contains("→ Claude Code"),
        "{said}"
    );
    let status = f.command(TERMOS).args(["harness", "status"]).output();
    let status = both(&status.expect("termos"));
    assert!(
        status.contains("`config.toml` in its account's folder"),
        "{status}"
    );
    // The user has looked.
    let ok = f
        .command(TERMOS)
        .args(["agent", "changed", "--ok"])
        .output();
    assert!(both(&ok.expect("termos")).contains("It is right, you say."));
    let (_, said) = f.run(&["review"]);
    assert!(f.home.join(".codex/started").exists(), "{said}");
}
