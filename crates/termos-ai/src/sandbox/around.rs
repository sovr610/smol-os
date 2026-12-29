// SPDX-License-Identifier: GPL-3.0-or-later
//! The sandbox around a whole agent CLI (D-159), not around one command.
//!
//! Such a CLI makes sandboxes of its own inside, for its commands. Three
//! things differ from [`super::wrap`]:
//!
//! - **No Landlock on files:** with it the kernel refuses every mount, so a
//!   bubblewrap inside does not start. Only Landlock's scopes stay
//!   (`sandbox-exec --scopes-only`): no signals to processes outside, and no
//!   abstract sockets of theirs (Linux 6.12).
//! - **Namespaces and mounts stay allowed** in the filter for system calls
//!   (D-167).
//! - **What is read-only inside a writable folder is no wall:** who may make
//!   a user namespace can move such a mount aside, with what is below it.
//!   What is hidden, and all that is outside of the writable folders, holds.
//!
//! bubblewrap has to be there: Landlock alone would hide nothing.

use std::path::{Path, PathBuf};

use termos_core::config::agents::SandboxMode;

use super::{Capabilities, SandboxError, Spec, build};
use crate::policy::canonical;

/// Something that is to be at a place in the sandbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bind {
    pub from: PathBuf,
    pub to: PathBuf,
    /// Else what is read-only, and left out where it cannot be had.
    pub write: bool,
}

/// How a CLI is wrapped as a whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cli {
    /// Nobody types into it: it gets no terminal, and the helper says when it
    /// starts the program ([`STARTED`]). A window needs its terminal, or it
    /// does not learn of a new size.
    pub headless: bool,
}

/// What the helper writes to stderr just before the program begins. Without
/// this line nothing of the program ran, whatever went wrong.
pub const STARTED: &str = "termos sandbox-exec: started";

/// How the helper begins the line that says why the program does not start.
pub const CANNOT_RUN: &str = "termos sandbox-exec: cannot run ";

/// The command line that runs the CLI `argv` under `spec`, or an error:
/// never less than the whole.
pub fn wrap_cli(
    spec: &Spec,
    binds: &[Bind],
    caps: &Capabilities,
    helper: &Path,
    cli: Cli,
    argv: &[String],
) -> Result<Vec<String>, SandboxError> {
    if !cfg!(target_os = "linux") {
        return Err(SandboxError("TermOS has none for this system".into()));
    }
    if caps.bwrap.is_none() {
        let why = caps.missing();
        return Err(SandboxError(
            why.unwrap_or_else(|| "bubblewrap is not installed".into()),
        ));
    }
    // Sockets would stay in sight.
    if !caps.masks {
        return Err(SandboxError("bubblewrap is older than 0.5.0".into()));
    }
    let mode = SandboxMode::Required;
    build(spec, binds, Some(cli), caps, mode, Some(helper), argv)
}

/// The mounts of `binds`, in the form of [`super::bwrap`]'s, whose others are
/// `there`. `hidden` as the kernel names it.
pub(super) fn mounts(
    binds: &[Bind],
    hidden: &[PathBuf],
    there: &[(PathBuf, Vec<String>)],
) -> Result<Vec<(PathBuf, Vec<String>)>, SandboxError> {
    // What is there is out of sight inside: bubblewrap makes the place anew.
    let empty = |to: &Path| {
        let over = there.iter().filter(|(m, _)| to != m && to.starts_with(m));
        let over = over.max_by_key(|(m, _)| m.components().count());
        over.is_some_and(|(_, how)| how.first().is_some_and(|h| h == "--tmpfs"))
    };
    let mut out = Vec::new();
    for b in binds {
        let to = target(&b.to);
        let from = std::fs::canonicalize(&b.from);
        // bubblewrap does not mount on a link.
        let link = to.symlink_metadata().is_ok_and(|m| m.is_symlink()) && !empty(&to);
        let from = match from {
            Ok(f) if !link => f,
            _ if !b.write => continue,
            _ => {
                return Err(SandboxError(format!(
                    "{} cannot be put into it",
                    b.to.display()
                )));
            }
        };
        // A link in a folder that agents write could lead to any key. What is
        // hidden is only shown at its own place, when that was asked for.
        if !b.write && from != to && hidden.iter().any(|h| from.starts_with(h)) {
            tracing::warn!("{} stays hidden: it leads there", b.to.display());
            continue;
        }
        let how = if b.write { "--bind" } else { "--ro-bind" };
        let text = |p: &Path| p.display().to_string();
        out.push((to.clone(), vec![how.into(), text(&from), text(&to)]));
    }
    Ok(out)
}

/// `p` with its folder as the kernel names it, not what `p` leads to.
pub fn target(p: &Path) -> PathBuf {
    match (p.parent(), p.file_name()) {
        (Some(dir), Some(name)) => canonical(dir).join(name),
        _ => p.to_owned(),
    }
}

/// What makes a program that is to start inside visible there, and keeps it
/// as it is where the CLI may write: it runs outside too.
pub(super) fn programs(all: &[&Path], mounts: &[(PathBuf, Vec<String>)]) -> Vec<String> {
    let mut out = Vec::new();
    for given in all.iter().filter(|p| p.is_absolute()) {
        let Ok(real) = std::fs::canonicalize(given) else {
            continue;
        };
        let given = target(given);
        let mut places = vec![&real];
        if given != real {
            places.push(&given);
        }
        for at in places {
            // The last one is what is seen.
            let mount = mounts.iter().rev().find(|(m, _)| at.starts_with(m));
            let shown = match mount.and_then(|(_, how)| how.first()) {
                Some(how) if how == "--bind" => *at != real,
                Some(how) if how == "--ro-bind" => true,
                Some(_) => false,
                None => !["/tmp", "/dev"].iter().any(|d| at.starts_with(d)),
            };
            if !shown {
                out.extend([
                    "--ro-bind".into(),
                    real.display().to_string(),
                    at.display().to_string(),
                ]);
            }
        }
    }
    out
}

/// A command that does nothing, in two sandboxes one inside the other, as
/// Claude Code makes them for each of its commands: bubblewrap, and in it a
/// helper with namespaces of its own. Some systems (Ubuntu with its AppArmor
/// profile) let only the first of them work.
pub fn nested_probe(bwrap: &Path) -> Vec<String> {
    #[cfg(unix)]
    let root = termos_core::paths::current_uid() == 0;
    #[cfg(not(unix))]
    let root = false;
    let outer = [
        "--new-session",
        "--die-with-parent",
        "--unshare-net",
        "--ro-bind",
        "/",
        "/",
        "--dev",
        "/dev",
        "--unshare-pid",
        "--unshare-user",
        "--cap-drop",
        "ALL",
    ];
    // Claude Code lets root keep this one: the second cannot name root
    // without it.
    let of_root = ["--cap-add", "CAP_SETFCAP"];
    let inner = [
        "--unshare-user",
        "--unshare-pid",
        "--ro-bind",
        "/",
        "/",
        "--dev",
        "/dev",
    ];
    let proc = ["--proc", "/proc"];
    let bwrap = bwrap.display().to_string();
    let words = |all: &[&str]| all.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>();
    let mut v = vec![bwrap.clone()];
    v.extend(words(&outer));
    if root {
        v.extend(words(&of_root));
    }
    v.extend(words(&proc));
    v.extend(["--".into(), bwrap]);
    v.extend(words(&inner));
    // Root's `/proc` cannot be mounted a second time. Claude Code's helper
    // goes on with the first.
    if !root {
        v.extend(words(&proc));
    }
    v.extend(["--".into(), "true".into()]);
    v
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::super::{Landlock, Network, answers_names};
    use super::*;

    const HEADLESS: Cli = Cli { headless: true };

    fn caps() -> Capabilities {
        Capabilities {
            bwrap: Some("/usr/bin/bwrap".into()),
            refused: None,
            masks: true,
            landlock: Landlock::Full,
            ..Capabilities::none()
        }
    }

    /// A home folder with sign-ins, an account and a project, not in `/tmp`.
    fn home() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir_in("/var/tmp").expect("tempdir");
        let home = canonical(dir.path());
        for d in [".ssh", ".claude/skills", "account", "proj/.git"] {
            std::fs::create_dir_all(home.join(d)).expect("mkdir");
        }
        for f in [".ssh/id", "account/settings.json", "account/state.json"] {
            std::fs::write(home.join(f), "x").expect("write");
        }
        (dir, home)
    }

    fn spec(home: &Path) -> Spec {
        Spec {
            workspace: home.join("proj"),
            writable: vec![home.join("account")],
            readable: Vec::new(),
            hidden: vec![home.join(".ssh"), home.join(".claude")],
            hide_sockets: false,
            network: Network::Full,
            cwd: home.join("proj"),
            keep_env: true,
            git_writable: false,
        }
    }

    fn line(spec: &Spec, binds: &[Bind], cli: Cli) -> String {
        let argv = ["/usr/bin/claude".to_owned(), "-p".into()];
        let helper = Path::new("/usr/bin/termos");
        let v = wrap_cli(spec, binds, &caps(), helper, cli, &argv);
        format!(" {} ", v.expect("wrapped").join(" "))
    }

    fn at(line: &str, what: &str) -> usize {
        line.find(&format!(" {what} "))
            .unwrap_or_else(|| panic!("{what}: {line}"))
    }

    fn bind(from: PathBuf, to: PathBuf, write: bool) -> Bind {
        Bind { from, to, write }
    }

    /// Such rules would keep the CLI's own sandbox from mounting anything.
    #[test]
    fn a_box_has_no_landlock_on_files() {
        let (_dir, home) = home();
        let text = line(&spec(&home), &[], HEADLESS);
        assert!(
            text.ends_with(
                " -- /usr/bin/termos sandbox-exec --scopes-only --tell -- /usr/bin/claude -p "
            ),
            "{text}"
        );
        assert!(!text.contains(" --write ") && !text.contains(" --net "));
        at(&text, "--die-with-parent --unshare-all --new-session");
        at(&text, "--cap-drop ALL --share-net");
        // A window needs its terminal, and nobody waits for the word.
        let window = line(&spec(&home), &[], Cli { headless: false });
        assert!(!window.contains("--new-session") && !window.contains("--tell"));

        // Never less than all of it.
        let argv = ["x".to_owned()];
        for less in [
            Capabilities {
                bwrap: None,
                ..caps()
            },
            Capabilities {
                masks: false,
                ..caps()
            },
        ] {
            let no = wrap_cli(
                &spec(&home),
                &[],
                &less,
                Path::new("/usr/bin/termos"),
                HEADLESS,
                &argv,
            );
            assert!(no.is_err(), "{no:?}");
        }
    }

    #[test]
    fn read_only_binds_come_after_the_folder_they_are_in() {
        let (_dir, home) = home();
        let account = home.join("account");
        let settings = account.join("settings.json");
        let state = home.join(".claude.json");
        std::fs::write(&state, "{}").expect("write");
        let mut spec = spec(&home);
        spec.hidden.push(state.clone());
        let binds = [
            // Before its folder in the list, and by way of a link.
            bind(settings.clone(), settings.clone(), false),
            bind(account.join("state.json"), state.clone(), true),
            bind(account.join("missing"), account.join("missing"), false),
        ];
        let text = line(&spec, &binds, HEADLESS);
        let both = |p: &Path| format!("{0} {0}", p.display());
        let folder = at(&text, &format!("--bind {}", both(&account)));
        let over = at(&text, &format!("--ro-bind {}", both(&settings)));
        assert!(folder < over, "{text}");
        let state_at = format!(
            "--bind {} {}",
            account.join("state.json").display(),
            state.display()
        );
        at(&text, &state_at);
        assert!(!text.contains("missing"), "{text}");
        // Not hidden behind something else as well.
        let null = format!("/dev/null {}", state.display());
        assert!(!text.contains(&null), "{text}");

        // What has to be writable is there, or nothing starts.
        let gone = bind(home.join("gone"), state.clone(), true);
        let argv = ["x".to_owned()];
        let helper = Path::new("/usr/bin/termos");
        assert!(wrap_cli(&spec, &[gone], &caps(), helper, HEADLESS, &argv).is_err());
    }

    /// The account's folder is written by agents, and so are the links in it.
    #[test]
    fn a_bind_never_shows_what_is_hidden() {
        let (_dir, home) = home();
        let theirs = home.join(".claude");
        let keys = home.join(".ssh");
        let link = theirs.join("commands");
        std::os::unix::fs::symlink(&keys, &link).expect("link");
        let binds = [
            bind(theirs.join("skills"), theirs.join("skills"), false),
            bind(link.clone(), link.clone(), false),
            bind(keys.clone(), theirs.join("agents"), false),
            bind(keys.join("id"), theirs.join("rules"), false),
            bind(theirs.clone(), theirs.join("plugins"), false),
        ];
        let text = line(&spec(&home), &binds, HEADLESS);
        let hidden = at(&text, &format!("--tmpfs {}", theirs.display()));
        let skills = theirs.join("skills");
        let shown = at(&text, &format!("--ro-bind {0} {0}", skills.display()));
        assert!(hidden < shown, "{text}");
        for name in ["commands", "agents", "rules", "plugins"] {
            assert!(!text.contains(&format!("{}/{name} ", theirs.display())));
        }
        assert!(!text.contains(&format!("--ro-bind {}", keys.display())));
    }

    /// A project that is only read, with keys in it.
    #[test]
    fn a_project_does_not_show_what_is_hidden_in_it() {
        let (_dir, home) = home();
        let config = home.join(".config");
        std::fs::create_dir_all(config.join("gh")).expect("mkdir");
        let reads = Spec {
            workspace: home.join("account"),
            writable: Vec::new(),
            hidden: vec![config.join("gh")],
            cwd: config.clone(),
            ..spec(&home)
        };
        let text = line(&reads, &[], HEADLESS);
        let project = at(&text, &format!("--ro-bind {0} {0}", config.display()));
        let hidden = at(&text, &format!("--tmpfs {}/gh", config.display()));
        assert!(project < hidden, "{text}");
        assert_eq!(text.matches(&format!(" {} ", config.display())).count(), 2);
    }

    #[test]
    fn the_program_is_seen_and_stays_as_it_is() {
        let (_dir, home) = home();
        let private = |p: &Path| vec!["--tmpfs".into(), p.display().to_string()];
        let writable = |p: &Path| vec!["--bind".into(), p.display().to_string()];
        let program = home.join(".claude/claude");
        let link = home.join("account/claude");
        std::fs::write(&program, "").expect("write");
        std::os::unix::fs::symlink(&program, &link).expect("link");
        let both = |from: &Path, to: &Path| {
            ["--ro-bind".to_owned(), from.display().to_string()]
                .into_iter()
                .chain([to.display().to_string()])
                .collect::<Vec<_>>()
        };
        let hidden = [(home.join(".claude"), private(&home.join(".claude")))];
        assert_eq!(programs(&[&program], &hidden), both(&program, &program));
        // The link shows by itself.
        assert_eq!(programs(&[&link], &hidden), both(&program, &program));
        // The CLI may write there: a program it changed would run outside.
        let open = [(home.clone(), writable(&home))];
        assert_eq!(programs(&[&link], &open), both(&program, &program));
        // A link that is out of sight is there as the file it leads to.
        let gone = [(home.join("account"), private(&home.join("account")))];
        assert_eq!(programs(&[&link], &gone), both(&program, &link));
        assert!(programs(&[&program, Path::new("claude")], &[]).is_empty());
        let sh = Path::new("/bin/sh");
        assert!(programs(&[sh, Path::new("/nowhere/x")], &open).is_empty());
    }

    /// Without them a user that SSSD knows has no name and no home folder.
    /// A program without the network gets none that looks up hosts: that is a
    /// way out.
    #[test]
    fn name_services_are_not_hidden() {
        let users = Path::new("/var/lib/sss/pipes/nss");
        let hosts = Path::new("/run/systemd/resolve/io.systemd.Resolve");
        let other = Path::new("/run/dbus/system_bus_socket");
        for (socket, with, without) in [
            (users, true, true),
            (
                Path::new("/run/systemd/userdb/io.systemd.Multiplexer"),
                true,
                true,
            ),
            (hosts, true, false),
            (Path::new("/var/run/nscd/socket"), true, false),
            (other, false, false),
        ] {
            assert_eq!(answers_names(socket, &Network::Full), with, "{socket:?}");
            let only = Network::Only {
                listen: Vec::new(),
                at: PathBuf::new(),
            };
            for network in [Network::None, Network::Local, only] {
                assert_eq!(answers_names(socket, &network), without, "{socket:?}");
            }
        }
    }

    #[test]
    fn the_probe_has_two_levels() {
        let v = nested_probe(Path::new("/usr/bin/bwrap"));
        assert_eq!(v.iter().filter(|a| *a == "/usr/bin/bwrap").count(), 2);
        assert_eq!(v.last().map(String::as_str), Some("true"));
    }
}
