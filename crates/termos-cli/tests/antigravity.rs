// SPDX-License-Identifier: GPL-3.0-or-later
//! Antigravity CLI (D-156), with the real `termos` and a stand-in for Google's
//! program that writes down how it was run, and one for `curl`: what is said
//! before it is installed, what TermOS starts it with, and what it never does.

#![cfg(unix)]

mod common;

use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::Arc;
use std::time::Duration;

use common::{Env, Termos, write_script};

const T: Duration = Duration::from_secs(30);

/// Google's program: what its commands say, and each start in `calls`.
fn agy(calls: &Path) -> String {
    format!(
        "#!/bin/sh\n\
         echo \"agy own-updates=${{AGY_CLI_DISABLE_AUTO_UPDATE:-on}} pin=${{TERMOS_ACCOUNT_ANTIGRAVITY:-none}} [$*]\" >> '{}'\n\
         case \"$*\" in\n\
         'login --status') echo 'Signed in as you@example.com (Google AI Pro)';;\n\
         'mcp remove termos') exit 1;;\n\
         esac\n",
        calls.display()
    )
}

struct World {
    dir: tempfile::TempDir,
    env: Arc<Env>,
}

impl World {
    /// Without a program of Google's on this computer. `first` come before
    /// everything else on `PATH`; `vars` are more of the environment.
    fn new(first: &[&Path], vars: Vec<(&'static str, PathBuf)>) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let at = |name: &str| dir.path().join(name);
        write_script(
            &at("curl"),
            &format!(
                "#!/bin/sh\n\
                 while [ $# -gt 1 ]; do case \"$1\" in --output) out=$2; shift;; esac; shift; done\n\
                 echo \"$1\" >> '{asked}'\n\
                 case \"$1\" in\n\
                 */latest) from=latest;;\n\
                 */manifest.json) from=manifest.json;;\n\
                 *.tar.gz) from=cli.tar.gz;;\n\
                 *) exit 22;;\n\
                 esac\n\
                 cat '{dir}/'\"$from\" > \"${{out:-/dev/stdout}}\"\n",
                asked = at("asked").display(),
                dir = dir.path().display(),
            ),
        );
        let path = std::env::var_os("PATH").unwrap_or_default();
        let others = std::env::split_paths(&path).filter(|d| !d.join("agy").exists());
        let path = std::env::join_paths(
            first
                .iter()
                .map(|p| (*p).to_owned())
                .chain([dir.path().to_owned()])
                .chain(others),
        );
        let mut all: Vec<(&'static str, PathBuf)> = vec![("PATH", path.expect("PATH").into())];
        all.extend(vars);
        let env = Env::with_vars("", all);
        Self { dir, env }
    }

    /// Google's server has a release for this computer.
    fn with_a_release(self) -> Self {
        let at = |name: &str| self.dir.path().join(name);
        let src = at("src");
        std::fs::create_dir(&src).expect("mkdir");
        write_script(&src.join("antigravity"), &agy(&self.calls()));
        let tar = std::process::Command::new("tar")
            .arg("-czf")
            .arg(at("cli.tar.gz"))
            .arg("-C")
            .arg(&src)
            .arg("antigravity")
            .status();
        assert!(tar.expect("tar").success());
        let sum = {
            use sha2::{Digest as _, Sha512};
            let bytes = std::fs::read(at("cli.tar.gz")).expect("read");
            let sum = Sha512::digest(bytes);
            sum.iter().map(|b| format!("{b:02x}")).collect::<String>()
        };
        let builds: serde_json::Map<String, serde_json::Value> =
            ["linux-x64", "linux-arm", "darwin-x64", "darwin-arm"]
                .map(|p| {
                    let url = format!(
                        "https://storage.googleapis.com/antigravity-public/antigravity-cli/9.9.9-1/{p}/cli.tar.gz"
                    );
                    (p.to_owned(), serde_json::json!({ "url": url, "sha512": sum }))
                })
                .into_iter()
                .collect();
        let manifest = serde_json::json!({ "version": "9.9.9", "platforms": builds });
        std::fs::write(at("manifest.json"), manifest.to_string()).expect("write");
        std::fs::write(at("latest"), "9.9.9\n").expect("write");
        self
    }

    /// The user has installed it themselves.
    fn with_their_own(self) -> Self {
        write_script(&self.dir.path().join("agy"), &agy(&self.calls()));
        self
    }

    fn calls(&self) -> PathBuf {
        self.dir.path().join("calls")
    }

    /// How it was started so far.
    fn called(&self) -> String {
        std::fs::read_to_string(self.calls()).unwrap_or_default()
    }

    /// Whether something was asked of Google's server.
    fn fetched(&self) -> bool {
        self.dir.path().join("asked").exists()
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.env.run(args);
        assert!(
            out.status.success(),
            "termos {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr)
        );
        text(&out.stdout)
    }

    fn fails(&self, args: &[&str]) -> (Output, String) {
        let out = self.env.run(args);
        assert!(!out.status.success(), "termos {}", args.join(" "));
        let why = text(&out.stderr);
        (out, why)
    }

    fn data(&self) -> PathBuf {
        self.env.paths().data_dir
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Google's program needs glibc, also where its stand-in would not.
fn no_build_here() -> bool {
    !termos_devkit::antigravity::has_glibc()
}

#[test]
fn it_is_not_installed_without_a_yes() {
    if no_build_here() {
        return;
    }
    let w = World::new(&[], Vec::new()).with_a_release();
    // Nobody is there to answer.
    for args in [
        ["agent", "install", "antigravity"],
        ["agent", "install", "agy"],
        ["agent", "update", "antigravity"],
    ] {
        let (out, why) = w.fails(&args);
        assert!(
            why.contains("needs your yes") && why.contains("add --yes"),
            "{why}"
        );
        let said = text(&out.stdout);
        assert!(said.contains("Google decides who may use it"), "{said}");
    }
    // An Enter is no yes: also in the window that would open it.
    for args in [
        &["agent", "install", "antigravity"][..],
        &["agent", "external", "antigravity"],
    ] {
        let mut t = Termos::spawn(Arc::clone(&w.env), args);
        t.wait_output(T, "[y/N]");
        assert!(!w.fetched(), "it is asked first");
        t.send(b"\r");
        t.wait_output(T, "nothing was installed");
        assert!(t.wait_exit(T).success(), "a no is no error");
    }
    assert!(!w.fetched() && w.called().is_empty());
    assert!(!w.data().join("agents").exists());

    // A yes is asked for once.
    let mut t = Termos::spawn(Arc::clone(&w.env), &["agent", "install", "antigravity"]);
    t.wait_output(T, "[y/N]");
    t.send(b"y\r");
    t.wait_output(T, "Antigravity CLI is ready. Start it with `agy`");
    assert!(t.wait_exit(T).success());
    let again = w.ok(&["agent", "install", "antigravity"]);
    assert!(
        again.contains("Antigravity CLI 9.9.9 is installed"),
        "{again}"
    );
    assert!(!again.contains("Google decides"), "{again}");
}

/// An agent could else start the installation and say yes itself.
#[test]
fn only_the_user_says_yes() {
    if no_build_here() {
        return;
    }
    let w = World::new(&[], Vec::new()).with_a_release();
    let mut t = Termos::start_in(Arc::clone(&w.env));
    t.wait_ready();
    t.send(b"tos agent install antigravity\r");
    t.wait_for("the question", T, |s| s.contains("[y/N]"));
    let out = t.run(&["msg", "pane.send-text", r#"{"text":"y\r"}"#]);
    let why = text(&out.stderr);
    assert!(
        !out.status.success() && why.contains("only the user answers"),
        "{why}"
    );
    t.send(b"\r");
    t.wait_for("their answer", T, |s| s.contains("nothing was installed"));
    assert!(!w.fetched());
    drop(t.run(&["kill-server"]));
    t.wait_exit(T);
}

/// In the window that TermOS opens on a terminal of the usual size, the
/// sentence that people lost their access must not be above its edge.
#[test]
fn a_small_window_shows_all_of_it_before_it_asks() {
    if no_build_here() {
        return;
    }
    let w = World::new(&[], Vec::new()).with_a_release();
    let mut t = Termos::spawn_sized(Arc::clone(&w.env), &[], (80, 24));
    t.wait_ready();
    let open = r#"{"command":"agent.external antigravity"}"#;
    assert!(t.run(&["msg", "command.run", open]).status.success());
    let first = t.wait_for("the beginning", T, |s| s.contains("[Enter shows the rest]"));
    let flat = first.replace(['│', '┃'], " ");
    let flat = flat.split_whitespace().collect::<Vec<_>>().join(" ");
    for part in [
        "Google's own program",
        "some people report that Google closed",
    ] {
        assert!(flat.contains(part), "{part} in {first}");
    }
    assert!(!first.contains("[y/N]"), "{first}");
    // A key that was meant for what was there before is no answer.
    std::thread::sleep(termos_core::agents::Calm::TIME * 2);
    t.send(b"y\r");
    let last = t.wait_for("the question", T, |s| s.contains("[y/N]"));
    assert!(last.contains("accepts Google's terms"), "{last}");
    assert!(!w.fetched(), "a yes to the first page is none");
    drop(t.run(&["kill-server"]));
    t.wait_exit(T);
}

#[test]
fn its_mcp_server_is_added_by_its_own_command() {
    if no_build_here() {
        return;
    }
    let w = World::new(&[], Vec::new()).with_a_release();
    let said = w.ok(&["agent", "install", "antigravity", "--yes"]);
    assert!(said.contains("Google decides who may use it"), "{said}");
    assert!(said.contains("checksum verified"), "{said}");
    assert!(said.contains("(`agy mcp list` shows it)"), "{said}");
    let program = w.data().join("agents/antigravity/9.9.9/agy");
    assert!(program.is_file(), "{said}");
    let link = w.data().join("bin/agy");
    assert!(link.exists(), "`agy` in every window");
    let calls = w.called();
    let lines: Vec<&str> = calls.lines().collect();
    let [remove, add] = lines[..] else {
        panic!("it was started for nothing else: {calls}");
    };
    // Its own updates are off already then.
    assert_eq!(remove, "agy own-updates=true pin=none [mcp remove termos]");
    assert!(
        add.starts_with("agy own-updates=true pin=none [mcp add termos -- /")
            && add.ends_with("termos mcp serve]"),
        "{add}"
    );
    // TermOS's skills, in the folder that it reads.
    let skills = w.env.path().join(".agents/skills/termos/SKILL.md");
    assert!(skills.exists(), "{said}");

    // Its file can hold comments: nothing is said of what cannot be read.
    let config = w.env.path().join(".gemini/config");
    std::fs::create_dir_all(&config).expect("mkdir");
    let state = |text: &str| {
        std::fs::write(config.join("mcp_config.json"), text).expect("write");
        w.ok(&["agent", "status"])
    };
    let own = |s: &str| {
        let s = s.split("Antigravity CLI").nth(1);
        s.expect("listed").to_owned()
    };
    let there = own(&state(
        r#"{"mcpServers":{"termos":{"command":"/termos","args":["mcp","serve"]}}}"#,
    ));
    assert!(there.contains("9.9.9"), "{there}");
    assert!(there.contains("MCP server: registered"), "{there}");
    let not = own(&state(r#"{"mcpServers":{}}"#));
    assert!(
        not.contains("not registered (`termos mcp register antigravity`)"),
        "{not}"
    );
    let notes = own(&state("{ // mine\n \"mcpServers\": {} }"));
    assert!(!notes.contains("MCP server"), "{notes}");

    std::fs::remove_file(w.calls()).expect("calls");
    w.ok(&["mcp", "unregister", "antigravity"]);
    assert_eq!(
        w.called(),
        "agy own-updates=true pin=none [mcp remove termos]\n"
    );
    w.ok(&["agent", "remove", "antigravity"]);
    assert!(!program.exists() && !link.exists());
}

#[test]
fn sign_in_and_status_are_its_own() {
    // Over SSH no browser opens, on any system.
    let ssh = "203.0.113.1 50000 198.51.100.1 22";
    let w = World::new(&[], vec![("SSH_CONNECTION", ssh.into())]).with_their_own();
    let said = w.ok(&["account", "sign-in", "antigravity", "default"]);
    let signed_in = "signed in: Google AI Pro · you@example.com";
    assert!(said.contains(signed_in), "{said}");
    assert_eq!(
        w.called(),
        "agy own-updates=on pin=none [login --no-browser]\n\
         agy own-updates=on pin=none [login --status]\n"
    );
    std::fs::remove_file(w.calls()).expect("calls");
    // Its program is asked only when somebody asks TermOS.
    let list = w.ok(&["account", "list"]);
    assert!(!list.contains("Antigravity"), "{list}");
    let list = w.ok(&["account", "list", "antigravity"]);
    assert!(list.contains("● default"), "{list}");
    assert_eq!(w.called(), "");
    let status = w.ok(&["account", "status", "antigravity"]);
    assert!(status.contains(signed_in), "{status}");
    std::fs::remove_file(w.calls()).expect("calls");

    for args in [
        &["account", "add", "antigravity", "work"][..],
        &["account", "use", "antigravity", "default"],
        &["account", "label", "antigravity", "default", "Mine"],
        &["account", "budget", "antigravity", "default", "--week", "1"],
        &["account", "remove", "antigravity", "default", "--yes"],
    ] {
        let (_, why) = w.fails(args);
        assert!(
            why.contains("Antigravity CLI has one account"),
            "{args:?}: {why}"
        );
    }
    let (_, why) = w.fails(&["account", "key", "antigravity", "default"]);
    assert!(why.contains("keeps no key for it"), "{why}");
    let (_, why) = w.fails(&["account", "sign-in", "antigravity", "work"]);
    assert!(
        why.contains("no Antigravity CLI account named work"),
        "{why}"
    );
    assert_eq!(w.called(), "", "nothing was started for that");
    assert!(!w.data().join("accounts").exists());
}

/// Before 1.5.28 it had no such commands: nothing is said of who is signed in.
#[test]
fn an_old_one_does_not_say_who_is_signed_in() {
    let w = World::new(&[], Vec::new());
    write_script(
        &w.dir.path().join("agy"),
        "#!/bin/sh\necho 'flag provided but not defined: -status' >&2\nexit 2\n",
    );
    let status = w.ok(&["account", "status", "antigravity"]);
    assert!(!status.contains("signed in"), "{status}");
    assert!(status.contains("did not answer"), "{status}");
    let (_, why) = w.fails(&["account", "sign-in", "antigravity", "default"]);
    assert!(why.contains("start `agy`, which asks for it"), "{why}");
}

/// A conversation that goes on by itself is one nobody asked for.
#[test]
fn a_restored_window_starts_without_arguments() {
    let w = World::new(&[], Vec::new()).with_their_own();
    let said = w.ok(&[
        "agent",
        "external",
        "--account",
        "default",
        "--resume",
        "--conversation",
        "c1",
        "antigravity",
    ]);
    assert!(
        said.contains("`/resume` in Antigravity CLI brings"),
        "{said}"
    );
    assert_eq!(w.called(), "agy own-updates=on pin=none []\n");
}

#[test]
fn updates_are_off_for_termos_copy_only() {
    if no_build_here() {
        return;
    }
    let w = World::new(&[], Vec::new()).with_a_release();
    w.ok(&["agent", "install", "antigravity", "--yes"]);
    std::fs::remove_file(w.calls()).expect("calls");
    w.ok(&["agent", "external", "antigravity"]);
    // Typed in a shell, through TermOS's link.
    let mut typed = w.env.command_in(w.env.path(), &["--version"]);
    let link = w.data().join("bin/agy");
    let run = {
        let mut c = std::process::Command::new(&link);
        c.arg("--version");
        for (k, v) in typed.get_envs() {
            match v {
                Some(v) => c.env(k, v),
                None => c.env_remove(k),
            };
        }
        c.status()
    };
    assert!(run.expect("runs").success());
    let _ = &mut typed;
    assert_eq!(
        w.called(),
        "agy own-updates=true pin=none []\nagy own-updates=true pin=none [--version]\n"
    );
    // Theirs is left as it is.
    let w = World::new(&[], Vec::new()).with_their_own();
    w.ok(&["agent", "external", "antigravity"]);
    assert_eq!(w.called(), "agy own-updates=on pin=none []\n");
}

/// Antigravity's editor brings an `agy` that opens the editor.
#[test]
fn the_editors_launcher_is_passed_over() {
    let editor = tempfile::tempdir().expect("tempdir");
    write_script(
        &editor.path().join("agy"),
        "#!/bin/sh\necho 'the editor opens'\nELECTRON_RUN_AS_NODE=1 exec /no/editor \"$@\"\n",
    );
    let w = World::new(&[editor.path()], Vec::new());
    let status = w.ok(&["agent", "status"]);
    let own = status.split("Antigravity CLI").nth(1).expect("listed");
    assert!(!own.contains("also on PATH"), "{status}");
    let w = World::new(&[editor.path()], Vec::new()).with_their_own();
    let status = w.ok(&["agent", "status"]);
    let theirs = w.dir.path().join("agy");
    assert!(
        status.contains(&format!("also on PATH: {}", theirs.display())),
        "{status}"
    );
    let said = w.ok(&["agent", "external", "antigravity"]);
    assert!(!said.contains("the editor opens"), "{said}");
    assert_eq!(w.called(), "agy own-updates=on pin=none []\n");
}

#[test]
fn no_hooks_are_written() {
    let w = World::new(&[], Vec::new()).with_their_own();
    let said = w.ok(&["agent", "hooks", "antigravity"]);
    assert!(said.contains("it needs no hooks"), "{said}");
    w.ok(&["agent", "external", "antigravity"]);
    w.ok(&["mcp", "register", "antigravity"]);
    let there = w.env.path().join(".gemini");
    assert!(!there.exists(), "TermOS writes nothing in its folder");
}
