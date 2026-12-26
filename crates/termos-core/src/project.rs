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

/// Whether `file` (a link itself, not what it leads to) is there and counts:
/// it is the user's own, root's, or of who has the folder it is in. Not what
/// someone else put into a folder all may write to (`/tmp/.git`,
/// `/tmp/termos.toml`).
#[cfg(unix)]
fn counts(file: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let Ok(m) = std::fs::symlink_metadata(file) else {
        return false;
    };
    let me = rustix::process::geteuid().as_raw();
    m.uid() == me || m.uid() == 0 || file.parent().and_then(owner) == Some(m.uid())
}

/// Windows has no `/tmp` everyone writes to; its files' owners say little.
#[cfg(not(unix))]
fn counts(file: &Path) -> bool {
    file.exists()
}

/// The folder `d` is in. What is above a link is not what is above the
/// folder it leads to.
fn above(d: &Path) -> Option<PathBuf> {
    if d.is_symlink() {
        let real = std::fs::canonicalize(d).ok()?;
        return real.parent().map(Path::to_owned);
    }
    d.parent().map(Path::to_owned)
}

/// `dir` and the folders above it that are the same project, the nearest
/// first, and whether the last is the top of a git repository.
fn walk(dir: &Path) -> (Vec<PathBuf>, bool) {
    let mut out = Vec::new();
    let mut next = Some(dir.to_owned());
    while let Some(d) = next {
        let top = counts(&d.join(".git"));
        next = above(&d);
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

/// A `.git` above `dir` that does not count, as someone else put it there:
/// other programs may still take it for the user's repository.
pub fn not_counted(dir: &Path) -> Option<PathBuf> {
    let all = std::iter::successors(Some(dir.to_owned()), |d| above(d));
    let mut gits = all.map(|d| d.join(".git")).filter(|g| g.exists());
    gits.next().filter(|g| !counts(g))
}

/// The `termos.toml` files in [`folders`], the nearest first.
pub fn files(dir: &Path) -> Vec<PathBuf> {
    folders(dir)
        .into_iter()
        .map(|d| d.join(FILE))
        .filter(|f| f.is_file() && counts(f))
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

/// Whether [`read`] refused the file as it is; it is then as if it were not
/// there.
pub fn is_refused(e: &Error) -> bool {
    e.kind() == ErrorKind::InvalidData
}

/// `file`'s text when it is an ordinary file inside `top` of at most
/// `limit` bytes. A link that leads out of the repository is not followed:
/// it could name anything the user can read, and what is read here can end
/// up in a prompt.
pub fn read_inside(top: &Path, file: &Path, limit: u64) -> Option<String> {
    let (text, whole) = read_start(top, file, limit)?;
    whole.then_some(text)
}

/// The start of a file inside `top`, and whether that is all of it.
pub fn read_start(top: &Path, file: &Path, limit: u64) -> Option<(String, bool)> {
    let real = std::fs::canonicalize(file).ok()?;
    let top = std::fs::canonicalize(top).ok()?;
    if !real.starts_with(&top) || !std::fs::metadata(&real).ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    std::fs::File::open(&real)
        .ok()?
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    let whole = bytes.len() as u64 <= limit;
    bytes.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
    // The same on a checkout with Windows' line ends.
    Some((text_of(&bytes).replace("\r\n", "\n"), whole))
}

/// A file's text without the mark it may begin with. Windows' own shell writes
/// UTF-16 (`echo … > AGENTS.md`).
fn text_of(bytes: &[u8]) -> String {
    let utf16 = |unit: fn([u8; 2]) -> u16| {
        let units = bytes[2..].chunks_exact(2).map(|b| unit([b[0], b[1]]));
        String::from_utf16_lossy(&units.collect::<Vec<_>>())
    };
    match bytes {
        [0xff, 0xfe, ..] => utf16(u16::from_le_bytes),
        [0xfe, 0xff, ..] => utf16(u16::from_be_bytes),
        [0xef, 0xbb, 0xbf, rest @ ..] => String::from_utf8_lossy(rest).into_owned(),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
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

    #[cfg(unix)]
    #[test]
    fn what_a_link_outside_names_is_not_read() {
        let dir = tempfile::tempdir().expect("tempdir");
        let top = dir.path().join("clone");
        std::fs::create_dir(&top).expect("mkdir");
        std::fs::write(dir.path().join("secret"), "KEY=1").expect("write");
        std::fs::write(top.join("AGENTS.md"), "rules\r\n").expect("write");
        let link = |to: &str, name: &str| {
            std::os::unix::fs::symlink(to, top.join(name)).expect("link");
        };
        link("../secret", "CLAUDE.md");
        link("/dev/zero", "endless");
        link("AGENTS.md", "inside");
        let read = |name: &str, most| read_inside(&top, &top.join(name), most);
        assert_eq!(read("CLAUDE.md", 100), None);
        assert_eq!(read("endless", 100), None);
        assert_eq!(read("inside", 100).as_deref(), Some("rules\n"));
        assert_eq!(read("AGENTS.md", 3), None, "not a part of it");
        let start = read_start(&top, &top.join("AGENTS.md"), 3);
        assert_eq!(start, Some(("rul".into(), false)));
    }

    /// As Windows' own shell writes one with `>`.
    #[test]
    fn a_text_of_windows_is_read() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("AGENTS.md");
        let text = "Gr\u{fc}\u{df}e\r\n@b.md";
        let units: Vec<u16> = std::iter::once(0xfeff).chain(text.encode_utf16()).collect();
        for bytes in [
            units.iter().flat_map(|u| u.to_le_bytes()).collect(),
            units.iter().flat_map(|u| u.to_be_bytes()).collect(),
            format!("\u{feff}{text}").into_bytes(),
        ] {
            let bytes: Vec<u8> = bytes;
            std::fs::write(&file, bytes).expect("write");
            let read = read_inside(dir.path(), &file, 100);
            assert_eq!(read.as_deref(), Some("Gr\u{fc}\u{df}e\n@b.md"));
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
        assert_eq!(not_counted(&mine), Some(dir.path().join(".git")));
        assert_eq!(files(&mine), Vec::<PathBuf>::new());
        // A repository of another user, as in a container where I am root:
        // the folder has the same owner, and one of mine is inside.
        std::os::unix::fs::chown(dir.path(), Some(12345), None).expect("chown");
        assert_eq!(repository(&mine).as_deref(), Some(dir.path()));
        assert_eq!(files(&mine).len(), 1);
        assert_eq!(not_counted(&mine), None);
    }
}
