// SPDX-License-Identifier: GPL-3.0-or-later
//! Which folders' `termos.toml` count for the project a folder is in
//! (D-135). Everything that reads one, and the question whether its
//! commands may run (D-131), goes through here, so that nothing is used
//! that was not asked about.

use std::io::{Error, ErrorKind, Read as _};
use std::path::{Path, PathBuf};

/// A project's own settings.
pub const FILE: &str = "termos.toml";

/// The most of it that is read: a larger one is none.
const MAX: u64 = 1024 * 1024;

/// Whose files count for someone working in a folder: the folder's owner's,
/// the user's own and the system's. Not those someone else put into a
/// folder all may write to (`/tmp/.git`, `/tmp/termos.toml`).
#[cfg(unix)]
struct Owners([u32; 3]);

#[cfg(unix)]
impl Owners {
    fn of(dir: &Path) -> Self {
        let me = rustix::process::geteuid().as_raw();
        Self([owner(dir).unwrap_or(me), me, 0])
    }

    /// Whether `file` (a link itself, not what it leads to) is there and is
    /// theirs.
    fn have(&self, file: &Path) -> bool {
        use std::os::unix::fs::MetadataExt as _;
        std::fs::symlink_metadata(file).is_ok_and(|m| self.0.contains(&m.uid()))
    }
}

/// Windows has no `/tmp` everyone writes to; its files' owners say little.
#[cfg(not(unix))]
struct Owners;

#[cfg(not(unix))]
impl Owners {
    fn of(_dir: &Path) -> Self {
        Self
    }

    fn have(&self, file: &Path) -> bool {
        file.exists()
    }
}

/// `dir` and the folders above it that are the same project, the nearest
/// first, and whether the last is the top of a git repository.
fn walk(dir: &Path) -> (Vec<PathBuf>, bool) {
    let theirs = Owners::of(dir);
    let mut out = Vec::new();
    let mut next = Some(dir.to_owned());
    while let Some(d) = next {
        let top = theirs.have(&d.join(".git"));
        // What is above a link is not what is above the folder.
        next = if d.is_symlink() {
            std::fs::canonicalize(&d)
                .ok()
                .and_then(|real| real.parent().map(Path::to_owned))
        } else {
            d.parent().map(Path::to_owned)
        };
        out.push(d);
        if top {
            return (out, true);
        }
    }
    let mine = owner(dir);
    out.truncate(out.iter().take_while(|d| owner(d) == mine).count().max(1));
    (out, false)
}

/// `dir` and the folders above it that are the same project, the nearest
/// first: up to the top of its git repository. Outside a repository, as
/// long as they have the same owner: what is above can be anyone's (`/tmp`).
pub fn folders(dir: &Path) -> Vec<PathBuf> {
    walk(dir).0
}

/// The top of the git repository `dir` is in.
pub fn repository(dir: &Path) -> Option<PathBuf> {
    let (mut folders, is_one) = walk(dir);
    folders.pop().filter(|_| is_one)
}

/// The `termos.toml` files in [`folders`], the nearest first.
pub fn files(dir: &Path) -> Vec<PathBuf> {
    let theirs = Owners::of(dir);
    folders(dir)
        .into_iter()
        .map(|d| d.join(FILE))
        .filter(|f| f.is_file() && theirs.have(f))
        .collect()
}

/// The text of a `termos.toml`. All who use one read it here: what the
/// question about it (D-135) could not read, nobody runs. An error for one
/// that is very large, or a link that leads out of its project (it could
/// name anything the user can read).
pub fn read(file: &Path) -> std::io::Result<String> {
    let other = |m: &str| Error::new(ErrorKind::InvalidData, m.to_owned());
    let real = std::fs::canonicalize(file)?;
    let top = file
        .parent()
        .and_then(|d| folders(d).pop())
        .and_then(|d| std::fs::canonicalize(d).ok());
    if !top.is_some_and(|t| real.starts_with(t)) {
        return Err(other("it is a link that leads out of the project"));
    }
    if !std::fs::metadata(&real)?.is_file() {
        return Err(other("it is not a file"));
    }
    let mut bytes = Vec::new();
    std::fs::File::open(&real)?
        .take(MAX + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX {
        return Err(other("it is larger than 1 MiB"));
    }
    String::from_utf8(bytes).map_err(|_| other("it is not text"))
}

#[cfg(unix)]
fn owner(dir: &Path) -> Option<u32> {
    use std::os::unix::fs::MetadataExt as _;
    std::fs::metadata(dir).ok().map(|m| m.uid())
}

#[cfg(not(unix))]
fn owner(_dir: &Path) -> Option<u32> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_project_ends_at_its_repository() {
        let dir = tempfile::tempdir().expect("tempdir");
        let top = dir.path().join("shared/clone");
        let deep = top.join("web/src");
        std::fs::create_dir_all(&deep).expect("mkdir");
        for d in [dir.path().join("shared"), top.clone(), top.join("web")] {
            std::fs::write(d.join(FILE), "").expect("write");
        }
        // No repository: all of the same owner.
        assert_eq!(files(&deep).len(), 3);
        std::fs::create_dir(top.join(".git")).expect("mkdir");
        assert_eq!(
            files(&deep),
            [top.join("web").join(FILE), top.join(FILE)],
            "not what is above it"
        );
        assert_eq!(folders(&top), std::slice::from_ref(&top));
    }

    /// Folders above `/tmp`-like places are someone else's.
    #[cfg(unix)]
    #[test]
    fn a_project_ends_at_another_owner() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mine = owner(dir.path());
        for d in folders(dir.path()) {
            assert_eq!(owner(&d), mine, "{}", d.display());
        }
    }

    /// What cannot be read whole is not read at all.
    #[test]
    fn only_a_plain_file_of_the_project_is_read() {
        let dir = tempfile::tempdir().expect("tempdir");
        let top = dir.path().join("clone");
        std::fs::create_dir_all(top.join(".git")).expect("mkdir");
        let file = top.join(FILE);
        let missing = read(&file).expect_err("none");
        assert_eq!(missing.kind(), ErrorKind::NotFound);
        std::fs::write(&file, "[tasks]\n").expect("write");
        assert_eq!(read(&file).expect("read"), "[tasks]\n");
        std::fs::write(&file, "# x\n".repeat(300_000)).expect("write");
        assert!(read(&file).expect_err("large").to_string().contains("MiB"));
        #[cfg(unix)]
        {
            std::fs::write(dir.path().join("out.toml"), "").expect("write");
            std::fs::remove_file(&file).expect("remove");
            std::os::unix::fs::symlink("../out.toml", &file).expect("link");
            assert!(read(&file).expect_err("out").to_string().contains("link"));
            // One inside is fine, and a folder reached through a link is
            // where it really is.
            std::fs::create_dir(top.join("sub")).expect("mkdir");
            std::fs::write(top.join("sub").join(FILE), "").expect("write");
            std::fs::remove_file(&file).expect("remove");
            std::os::unix::fs::symlink("sub/termos.toml", &file).expect("link");
            assert!(read(&file).is_ok());
            let link = dir.path().join("link");
            std::os::unix::fs::symlink(top.join("sub"), &link).expect("link");
            let top = std::fs::canonicalize(&top).expect("top");
            assert_eq!(folders(&link), [link.clone(), top.clone()]);
            assert_eq!(repository(&link), Some(top));
        }
    }

    /// What someone else put above, in a folder all may write to.
    #[cfg(unix)]
    #[test]
    fn someone_elses_files_do_not_count() {
        if !rustix::process::geteuid().is_root() {
            return; // Only root can give files away.
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let mine = dir.path().join("mine");
        std::fs::create_dir(&mine).expect("mkdir");
        std::fs::create_dir(dir.path().join(".git")).expect("mkdir");
        std::fs::write(dir.path().join(FILE), "").expect("write");
        assert_eq!(files(&mine).len(), 1);
        for f in [".git", FILE] {
            std::os::unix::fs::chown(dir.path().join(f), Some(12345), None).expect("chown");
        }
        assert_eq!(repository(&mine), None);
        assert_eq!(files(&mine), Vec::<PathBuf>::new());
    }
}
