// SPDX-License-Identifier: GPL-3.0-or-later
//! bubblewrap's command line (D-061): the namespaces, and what is mounted
//! where. In it TermOS's helper starts the command ([`super::helper_line`]).

use std::path::{Path, PathBuf};

use super::{
    Job, MOST_SOCKETS, Network, SandboxError, TOO_MANY_SOCKETS, around, listening_sockets,
};
use crate::policy::canonical;

/// Root's rights go with the sandbox: started by root, a command in it could
/// mount the system writable again and take away what hides the keys.
pub(super) const NO_CAPABILITIES: [&str; 2] = ["--cap-drop", "ALL"];

/// `inner` in bubblewrap, with what `job` lets it touch. `masks`: it can put
/// `/dev/null` in front of a socket ([`super::Capabilities::masks`]).
pub(super) fn command_line(
    bwrap: &Path,
    masks: bool,
    job: &Job<'_>,
    inner: Vec<String>,
) -> Result<Vec<String>, SandboxError> {
    let Job {
        spec,
        cli,
        first,
        argv,
        ..
    } = *job;
    // The doorway of its network is there like something of the caller's.
    let mut binds = job.binds.to_vec();
    if let Network::Only { at, .. } = &spec.network {
        binds.push(around::Bind {
            from: at.clone(),
            to: at.clone(),
            write: true,
        });
    }
    let mut v = vec![
        bwrap.display().to_string(),
        "--die-with-parent".into(),
        "--unshare-all".into(),
    ];
    if first {
        v.push("--as-pid-1".into());
    }
    if cli.is_some_and(|c| c.headless) {
        // It could type into the terminal TermOS was started from.
        v.push("--new-session".into());
    }
    v.extend(NO_CAPABILITIES.map(str::to_owned));
    if spec.network == Network::Full {
        v.push("--share-net".into());
    }
    for a in [
        "--ro-bind",
        "/",
        "/",
        "--dev",
        "/dev",
        "--proc",
        "/proc",
        "--tmpfs",
        "/tmp",
    ] {
        v.push(a.into());
    }
    let home = termos_core::paths::home().map(|h| canonical(&h));
    // Not through a link: inside, bubblewrap can make no folder below one.
    let writable: Vec<PathBuf> = job.writable.iter().map(|w| canonical(w)).collect();
    // In a folder without git `termos_core::programs` cannot tell. (With all of the
    // system to write in, this is the least of it.)
    let theirs = |w: &&PathBuf| w.parent().is_some() && bwrap.starts_with(w);
    if let Some(w) = writable.iter().find(theirs) {
        return Err(SandboxError(format!(
            "{} is in {}, which the command may change",
            bwrap.display(),
            w.display()
        )));
    }
    let sockets = if spec.hide_sockets && masks {
        let mut there = listening_sockets(&spec.network);
        // Not where they are out of sight already, or the command's own.
        there.retain(|s| {
            let covered = ["/tmp", "/dev", "/proc"].iter().any(|d| s.starts_with(d));
            let below = |all: &[PathBuf]| all.iter().any(|d| s.starts_with(d));
            !covered && !below(&spec.hidden) && !below(&writable)
        });
        not_too_many(there)?
    } else {
        Vec::new()
    };
    let text = |p: &Path| p.display().to_string();
    let mut mounts: Vec<(PathBuf, Vec<String>)> = Vec::new();
    let instead: Vec<PathBuf> = binds.iter().map(|b| around::target(&b.to)).collect();
    for h in spec.hidden.iter().chain(&sockets) {
        if !h.is_absolute() {
            continue;
        }
        // A link would be hidden, not what it leads to.
        let Ok(h) = std::fs::canonicalize(h) else {
            continue;
        };
        // Never the workspace itself. What it lives in is hidden around it
        // (a plugin's folder is in TermOS's state folder), but for the home
        // folder, which has the programs too.
        let around = writable.iter().any(|w| w.starts_with(&h));
        let everything = home.as_ref().is_some_and(|d| d.starts_with(&h));
        if writable.contains(&h) || (around && everything) || instead.contains(&h) {
            continue;
        }
        match std::fs::metadata(&h) {
            Ok(m) if m.is_dir() => mounts.push((h.clone(), vec!["--tmpfs".into(), text(&h)])),
            Ok(m) if !m.is_file() && !masks => {}
            Ok(_) => mounts.push((
                h.clone(),
                vec!["--ro-bind".into(), "/dev/null".into(), text(&h)],
            )),
            Err(_) => {}
        }
    }
    for w in writable.iter().filter(|w| w.exists()) {
        mounts.push((w.clone(), vec!["--bind".into(), text(w), text(w)]));
    }
    let hidden: Vec<PathBuf> = spec.hidden.iter().map(|h| canonical(h)).collect();
    mounts.extend(around::mounts(&binds, &hidden, &mounts)?);
    // Where the command starts must exist inside, even under the private
    // /tmp or a hidden folder: read-only unless it is writable anyway.
    let real = cli.map(|_| canonical(&spec.cwd));
    let cwd = real.as_ref().unwrap_or(&spec.cwd);
    let elsewhere = !writable.iter().any(|w| cwd.starts_with(w)) && cwd.exists();
    if cli.is_some() && elsewhere {
        // Before what is hidden in it: a CLI starts in a project that it only
        // reads, and that can be the user's `~/.config`.
        mounts.push((cwd.clone(), vec!["--ro-bind".into(), text(cwd), text(cwd)]));
    }
    // A mount covers what is mounted below it already: the outer ones first.
    // So `~/.ssh` stays hidden when the workspace is the home folder.
    mounts.sort_by_key(|(p, _)| p.components().count());
    let started = match (cli, job.helper) {
        (Some(_), Some(h)) => around::programs(&[h, Path::new(&argv[0])], &mounts),
        _ => Vec::new(),
    };
    // The helper starts inside: also when TermOS lies where nothing is to be
    // seen (started from `/tmp`, or from its own data folder).
    let helper = job.helper.filter(|_| cli.is_none()).filter(|h| {
        cfg!(target_os = "linux")
            && h.is_file()
            && (h.starts_with("/tmp") || mounts.iter().any(|(m, _)| h.starts_with(m)))
    });
    v.extend(mounts.into_iter().flat_map(|(_, args)| args));
    if !spec.git_writable {
        for p in job.outside.iter().chain(&job.protected) {
            let p = p.display().to_string();
            v.extend(["--ro-bind".into(), p.clone(), p]);
        }
    }
    if let Some(h) = helper {
        v.extend(["--ro-bind".into(), text(h), text(h)]);
    }
    v.extend(started);
    if cli.is_none() && elsewhere {
        v.extend([
            "--ro-bind".into(),
            spec.cwd.display().to_string(),
            spec.cwd.display().to_string(),
        ]);
    }
    v.extend([
        "--chdir".into(),
        spec.cwd.display().to_string(),
        "--".into(),
    ]);
    v.extend(inner);
    Ok(v)
}

/// `sockets`, if all of them can be hidden: none is left out without a word.
fn not_too_many(sockets: Vec<PathBuf>) -> Result<Vec<PathBuf>, SandboxError> {
    if sockets.len() > MOST_SOCKETS {
        return Err(SandboxError(TOO_MANY_SOCKETS.into()));
    }
    Ok(sockets)
}

#[cfg(all(test, unix))]
mod tests {
    use termos_core::config::agents::SandboxMode;

    use super::super::tests::{bubblewrap, spec};
    use super::super::{Capabilities, Landlock, Spec, wrap};
    use super::*;

    /// A plugin's folder is in the state folder: that is hidden around it
    /// (D-135). Nor does a path that is not whole stop the sandbox.
    #[test]
    fn what_the_workspace_lives_in_is_hidden_around_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = canonical(dir.path()).join("state");
        let own = state.join("plugins/clock");
        std::fs::create_dir_all(&own).expect("mkdir");
        let caps = Capabilities {
            bwrap: Some("/usr/bin/bwrap".into()),
            refused: None,
            masks: true,
            landlock: Landlock::None,
            ..Capabilities::none()
        };
        let argv = |workspace: &Path| {
            let spec = Spec {
                workspace: workspace.to_owned(),
                writable: Vec::new(),
                readable: Vec::new(),
                hidden: vec![state.clone(), "src".into()],
                hide_sockets: false,
                network: Network::None,
                cwd: workspace.to_owned(),
                keep_env: false,
                git_writable: false,
            };
            let argv = wrap(&spec, &caps, SandboxMode::Auto, None, &["true".into()]);
            argv.expect("wrapped").join(" ")
        };
        let text = argv(&own);
        let hide = text.find(&format!("--tmpfs {}", state.display()));
        let bind = text.find(&format!("--bind {}", own.display()));
        assert!(hide.is_some() && hide < bind, "{text}");
        assert!(!text.contains("--tmpfs src"), "{text}");
        assert!(!argv(&state).contains(&format!("--tmpfs {}", state.display())));
        // Reached through a link: what it leads to is hidden.
        {
            let (big, link) = (state.join("../big"), state.join("../recordings"));
            std::fs::create_dir(&big).expect("mkdir");
            std::os::unix::fs::symlink(&big, &link).expect("link");
            let spec = Spec {
                workspace: own.clone(),
                writable: Vec::new(),
                readable: Vec::new(),
                hidden: vec![link.clone(), state.join("gone")],
                hide_sockets: false,
                network: Network::None,
                cwd: own.clone(),
                keep_env: false,
                git_writable: false,
            };
            let argv = wrap(&spec, &caps, SandboxMode::Auto, None, &["true".into()]);
            let text = argv.expect("wrapped").join(" ");
            let big = canonical(&big);
            assert!(
                text.contains(&format!("--tmpfs {}", big.display())),
                "{text}"
            );
            assert!(
                !text.contains("recordings") && !text.contains("gone"),
                "{text}"
            );
        }
    }

    /// A program in another sandbox can listen on any number of them.
    #[test]
    fn no_socket_is_left_in_sight_without_a_word() {
        let sockets = |n: usize| (0..n).map(|i| format!("/s/{i}").into()).collect();
        assert_eq!(not_too_many(sockets(2000)).map(|s| s.len()), Ok(2000));
        assert!(not_too_many(sockets(2001)).is_err());
    }

    /// What makes the sandbox runs outside of it. With a virtual environment
    /// or `node_modules/.bin` on the `PATH`, an agent's command could have put
    /// it there.
    #[test]
    fn a_sandbox_the_command_may_change_is_not_used() {
        let dir = tempfile::tempdir().expect("tempdir");
        let top = canonical(dir.path());
        // Without git nobody can tell; but not one the command may change.
        let caps = Capabilities {
            bwrap: Some(top.join("ws/bin/bwrap")),
            ..bubblewrap()
        };
        std::fs::create_dir(top.join("ws")).expect("mkdir");
        // Also through a link.
        std::os::unix::fs::symlink(top.join("ws"), top.join("work")).expect("link");
        for ws in ["ws", "work"] {
            let mut spec = spec(&top);
            spec.workspace = top.join(ws);
            let refused = wrap(&spec, &caps, SandboxMode::Auto, None, &["x".into()]);
            let why = refused.expect_err("refused").0;
            assert!(why.contains("the command may change"), "{why}");
        }
        // Someone may work at the top of the system.
        let mut all = spec(&top);
        all.workspace = "/".into();
        assert!(wrap(&all, &caps, SandboxMode::Auto, None, &["x".into()]).is_ok());
    }

    /// The workspace is mounted over what was hidden in it, unless that comes
    /// after it: a home folder kept in git has the keys in it.
    #[cfg(target_os = "linux")]
    #[test]
    fn what_is_hidden_in_the_workspace_stays_hidden() {
        let dir = tempfile::tempdir().expect("tempdir");
        // As the kernel names it: the sandbox makes no folder below a link.
        let real = dir.path().canonicalize().expect("real");
        let home = real.join("home");
        let cache = home.join(".state/termos/cache");
        for d in [home.join(".ssh"), cache.clone()] {
            std::fs::create_dir_all(d).expect("mkdir");
        }
        let link = real.join("link");
        std::os::unix::fs::symlink(&home, &link).expect("link");
        for home in [&home, &link] {
            let s = Spec {
                workspace: home.clone(),
                writable: vec![home.join(".state/termos/cache")],
                hidden: vec![home.join(".ssh"), home.join(".state/termos")],
                cwd: home.clone(),
                ..spec(&real)
            };
            let argv = wrap(&s, &bubblewrap(), SandboxMode::Auto, None, &["x".into()]);
            let line = argv.expect("wrapped").join(" ");
            let at = |how: &str, p: &Path| {
                let mount = format!(" {how} {} ", p.display());
                line.find(&mount)
                    .unwrap_or_else(|| panic!("{mount}: {line}"))
            };
            let real = real.join("home");
            let workspace = at("--bind", &real);
            assert!(workspace < at("--tmpfs", &real.join(".ssh")), "{line}");
            let state = at("--tmpfs", &real.join(".state/termos"));
            assert!(workspace < state && state < at("--bind", &cache), "{line}");
        }
    }

    /// An old bubblewrap does not start when told to hide a socket; without
    /// it there would be no sandbox at all.
    #[cfg(target_os = "linux")]
    #[test]
    fn only_a_bubblewrap_that_can_is_told_to_hide_sockets() {
        let dir = tempfile::tempdir().expect("tempdir");
        let line = |masks| {
            let s = Spec {
                // No regular file either.
                hidden: vec!["/dev/full".into()],
                ..spec(dir.path())
            };
            let caps = Capabilities {
                masks,
                ..bubblewrap()
            };
            wrap(&s, &caps, SandboxMode::Auto, None, &["x".into()])
                .expect("wrapped")
                .join(" ")
        };
        assert!(line(true).contains("--ro-bind /dev/null /dev/full"));
        assert!(!line(false).contains("/dev/full"));
        let old = Capabilities {
            masks: false,
            ..bubblewrap()
        };
        assert!(old.describe(SandboxMode::Auto).contains("older than 0.5.0"));
    }

    /// A worktree has its git folders in the main checkout.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_repositorys_git_folder_is_mounted_read_only() {
        let dir = tempfile::tempdir().expect("tempdir");
        let d = canonical(dir.path());
        super::super::tests::checkouts(&d);
        let argv = vec!["true".to_owned()];
        let line = |git_writable| {
            let s = Spec {
                workspace: d.join("wt"),
                git_writable,
                ..spec(&d)
            };
            wrap(&s, &bubblewrap(), SandboxMode::Auto, None, &argv)
                .expect("wrap")
                .join(" ")
        };
        let (wt, main) = (d.join("wt"), d.join("main/.git"));
        let ro = format!("--bind {0} {0}", wt.display());
        let git = format!("--ro-bind {0}/.git {0}/.git", wt.display());
        let text = line(false);
        assert!(
            text.find(&ro) < text.find(&git) && text.contains(&git),
            "{text}"
        );
        assert!(!text.contains(&format!("-- --bind {0} {0}", main.display())));
        assert!(
            text.contains(&format!("--ro-bind {0} {0}", main.display())),
            "{text}"
        );
        // A `.git` file that names a hidden folder shows nothing of it.
        let ssh = d.join("home/.ssh");
        std::fs::create_dir_all(&ssh).expect("dir");
        std::fs::write(ssh.join("HEAD"), "x").expect("file");
        std::fs::write(d.join("cache/.git"), format!("gitdir: {}\n", ssh.display())).expect("file");
        let s = Spec {
            workspace: d.join("cache"),
            writable: vec![],
            git_writable: true,
            ..spec(&d)
        };
        let text = wrap(&s, &bubblewrap(), SandboxMode::Auto, None, &argv)
            .expect("wrap")
            .join(" ");
        assert!(
            !text.contains(&format!("bind {0} {0}", ssh.display())),
            "{text}"
        );
        let text = line(true);
        assert!(!text.contains(&git), "{text}");
        assert!(
            text.contains(&format!("--bind {0} {0}", main.display())),
            "{text}"
        );
    }
}
