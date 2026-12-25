// SPDX-License-Identifier: GPL-3.0-or-later
//! Which folders' `termos.toml` count for the project a folder is in
//! (D-135). Everything that reads one, and the question whether its
//! commands may run (D-131), goes through here, so that nothing is used
//! that was not asked about.

use std::path::{Path, PathBuf};

/// A project's own settings.
pub const FILE: &str = "termos.toml";

/// `dir` and the folders above it that are the same project, the nearest
/// first: up to the top of its git repository. Outside a repository, as
/// long as they have the same owner: what is above can be anyone's (`/tmp`).
pub fn folders(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for d in dir.ancestors() {
        out.push(d.to_owned());
        if d.join(".git").exists() {
            return out;
        }
    }
    let mine = owner(dir);
    out.truncate(out.iter().take_while(|d| owner(d) == mine).count().max(1));
    out
}

/// The `termos.toml` files in [`folders`], the nearest first.
pub fn files(dir: &Path) -> Vec<PathBuf> {
    folders(dir)
        .into_iter()
        .map(|d| d.join(FILE))
        .filter(|f| f.is_file())
        .collect()
}

#[cfg(unix)]
fn owner(dir: &Path) -> Option<u32> {
    use std::os::unix::fs::MetadataExt as _;
    std::fs::metadata(dir).ok().map(|m| m.uid())
}

/// Windows has no `/tmp` everyone writes to; its folders' owners say little.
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
}
