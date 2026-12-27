// SPDX-License-Identifier: GPL-3.0-or-later
//! Programs that TermOS starts by itself, found where no agent works.
//!
//! The first `git` on the `PATH` can be one an agent has put there: with a
//! project's virtual environment or `node_modules/.bin` in the `PATH`, its
//! folder comes first. TermOS starts git, the sandbox and the forges' tools
//! as the user, so they are not taken from a project.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::paths::plain;

fn real(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).map_or_else(|_| p.to_owned(), plain)
}

fn home() -> Option<PathBuf> {
    let name = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    let home = std::env::var_os(name).filter(|h| !h.is_empty())?;
    Some(real(Path::new(&home)))
}

/// Homebrew's own folder on Apple's computers is a git checkout too, with
/// the programs of the system in it.
const SYSTEM: &[&str] = &["/opt/homebrew"];

/// Whether no agent's work is in `dir`, a folder on the `PATH`: it is named in
/// full, and it is in no git checkout. The user's `home` folder kept in git
/// does not count as one, nor does what that lies in.
pub fn is_safe(dir: &Path, home: Option<&Path>) -> bool {
    if !dir.is_absolute() {
        return false;
    }
    let home = home.map(real);
    let whole = |d: &Path| {
        d.parent().is_none()
            || home.as_ref().is_some_and(|h| h.starts_with(d))
            || SYSTEM.iter().any(|s| d == Path::new(s))
    };
    let in_git = |dir: &Path| {
        let mut above = dir.ancestors().filter(|d| !whole(d));
        above.any(|d| d.join(".git").symlink_metadata().is_ok())
    };
    // Where a link leads counts as well as where it is.
    !in_git(dir) && !in_git(&real(dir))
}

/// The files that the program `name` can be. Windows adds the ending; one that
/// is named with it is that file.
fn files(name: &str, windows: bool) -> Vec<String> {
    match windows && !name.ends_with(".exe") {
        true => vec![format!("{name}.exe"), format!("{name}.cmd")],
        false => vec![name.to_owned()],
    }
}

/// The first `name` in the folders of `path` that no agent's work is in
/// ([`is_safe`]), and that is not below `here` either, the folder TermOS
/// works in: a project need not be in git.
pub fn find_in(name: &str, path: &OsStr, here: Option<&Path>) -> Option<PathBuf> {
    let home = home();
    // At the top of the system or of all of the user's, it says nothing.
    let here = here
        .map(real)
        .filter(|d| d.parent().is_some() && !home.as_ref().is_some_and(|h| h.starts_with(d)));
    let files = files(name, cfg!(windows));
    std::env::split_paths(path).find_map(|dir| {
        let file = files.iter().map(|f| dir.join(f)).find(|f| f.is_file())?;
        // What was looked at, wherever a link leads by then.
        let to = real(&file);
        let safe = |d: &Path| is_safe(d, home.as_deref());
        if safe(&dir)
            && to.parent().is_some_and(safe)
            && !here.as_ref().is_some_and(|h| to.starts_with(h))
        {
            return Some(file);
        }
        tracing::warn!("{} is not used: it lies in a project", file.display());
        None
    })
}

/// [`find_in`] this program's own `PATH`.
pub fn find(name: &str) -> Option<PathBuf> {
    let here = std::env::current_dir().ok();
    find_in(name, &std::env::var_os("PATH")?, here.as_deref())
}

/// The git that TermOS starts. Without one, a name that nothing has: to start
/// it says that git is missing.
pub fn git() -> &'static OsStr {
    static GIT: OnceLock<OsString> = OnceLock::new();
    GIT.get_or_init(|| {
        find("git").map_or_else(|| "git (none outside of a project)".into(), Into::into)
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn windows_adds_an_ending_only_where_there_is_none() {
        assert_eq!(files("gh", true), ["gh.exe", "gh.cmd"]);
        assert_eq!(files("explorer.exe", true), ["explorer.exe"]);
        assert_eq!(files("gh", false), ["gh"]);
    }

    #[test]
    fn a_program_is_not_taken_from_a_project() {
        let dir = tempfile::tempdir().expect("tempdir");
        let top = real(dir.path());
        let program = |d: &str| {
            let d = top.join(d);
            std::fs::create_dir_all(&d).expect("mkdir");
            std::fs::write(d.join("git"), "").expect("write");
            d
        };
        let (mine, system) = (program("home/proj/.venv/bin"), program("usr/bin"));
        let (own, dots) = (program("home/.local/bin"), program("home/dots/bin"));
        let home = top.join("home");
        for git in [home.join("proj/.git"), home.join("dots/.git")] {
            std::fs::create_dir(git).expect("mkdir");
        }
        // A worktree's is a file.
        let tree = program("trees/a/bin");
        std::fs::write(top.join("trees/a/.git"), "gitdir: /x\n").expect("write");
        let safe = |d: &Path| is_safe(d, Some(&home));
        assert!(!safe(&mine) && !safe(&dots) && !safe(&tree));
        assert!(safe(&system) && safe(&own));
        // Of whatever folder is the present one.
        for relative in ["", ".", "node_modules/.bin", "./node_modules/.bin"] {
            assert!(!safe(Path::new(relative)), "{relative}");
        }
        // Some keep the whole home folder in git, or all of the system.
        for git in [home.join(".git"), top.join(".git")] {
            std::fs::create_dir(git).expect("mkdir");
        }
        assert!(safe(&own) && !safe(&mine));
        assert!(!is_safe(&own, None));
        std::fs::remove_dir(top.join(".git")).expect("remove");

        // The first that is safe, by where it really is.
        let link = top.join("link");
        std::os::unix::fs::symlink(&mine, &link).expect("link");
        assert!(!safe(&link));
        let there = top.join("opt");
        std::fs::create_dir(&there).expect("mkdir");
        std::os::unix::fs::symlink(mine.join("git"), there.join("git")).expect("link");
        let path = |all: &[&Path]| std::env::join_paths(all).expect("PATH");
        let relative = Path::new("./node_modules/.bin");
        let all = path(&[relative, &mine, &link, &there, &system]);
        let found = |all: &OsStr, here: &Path| find_in("git", all, Some(here));
        let elsewhere = top.join("trees");
        assert_eq!(found(&all, &elsewhere), Some(system.join("git")));
        assert_eq!(found(&path(&[relative, &mine, &there]), &elsewhere), None);
        assert_eq!(find_in("socat", &all, None), None);
        // A project without git.
        let (plain, project) = (program("plain/.venv/bin"), top.join("plain"));
        let all = path(&[&plain, &system]);
        assert_eq!(found(&all, &project), Some(system.join("git")));
        assert_eq!(found(&all, Path::new("/")), Some(plain.join("git")));
    }
}
