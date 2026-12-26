// SPDX-License-Identifier: GPL-3.0-or-later
//! Files marked read in a review (D-139), kept until their change is
//! another one.
//!
//! The marks are in TermOS's state folder, a file per checkout: names and
//! hashes ([`crate::changes::print`]), nothing of the content.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The most files remembered for a checkout.
const MOST: usize = 5000;
/// A file of marks larger than this is not TermOS's.
const MAX_FILE: u64 = 4 * 1024 * 1024;

/// A checkout's marks.
#[derive(Debug, Clone, Default)]
pub struct Marks {
    /// Where they are kept (`None`: only in memory).
    file: Option<PathBuf>,
    read: BTreeMap<String, Mark>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Mark {
    /// What was read.
    print: String,
    /// When (Unix seconds).
    at: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct OnDisk {
    /// Which checkout, for whoever looks into the file.
    #[serde(default)]
    checkout: String,
    /// Its base, then the file.
    #[serde(default)]
    read: BTreeMap<String, Mark>,
}

/// A file read against one base is not read against another.
fn key(against: &str, path: &str) -> String {
    format!("{against}\t{path}")
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

impl Marks {
    /// The marks for the checkout at `top`, kept in `<state>/reviews`. Those
    /// that cannot be read are as if there were none.
    pub fn load(state_dir: &Path, top: &Path) -> Self {
        use sha2::Digest as _;
        let hash = sha2::Sha256::digest(top.as_os_str().as_encoded_bytes());
        let id: String = hash.iter().take(16).map(|b| format!("{b:02x}")).collect();
        let file = state_dir.join("reviews").join(format!("{id}.json"));
        let small = std::fs::metadata(&file).is_ok_and(|m| m.len() <= MAX_FILE);
        let read = small
            .then(|| std::fs::read(&file).ok())
            .flatten()
            .and_then(|b| serde_json::from_slice::<OnDisk>(&b).ok())
            .map(|d| d.read)
            .unwrap_or_default();
        Self {
            file: Some(file),
            read,
        }
    }

    /// What was read of `path` against `against`.
    pub fn get(&self, against: &str, path: &str) -> Option<&str> {
        self.read.get(&key(against, path)).map(|m| m.print.as_str())
    }

    /// Marks `path` read as it is now (`print`), or not read (`None`), and
    /// saves.
    pub fn set(
        &mut self,
        top: &Path,
        against: &str,
        path: &str,
        print: Option<String>,
    ) -> io::Result<()> {
        // Another window may have marked other files.
        if let Some(file) = &self.file
            && let Ok(b) = std::fs::read(file)
            && let Ok(d) = serde_json::from_slice::<OnDisk>(&b)
        {
            self.read = d.read;
        }
        let k = key(against, path);
        match print {
            Some(print) => {
                self.read.insert(k, Mark { print, at: now() });
            }
            None => {
                self.read.remove(&k);
            }
        }
        while self.read.len() > MOST {
            let oldest = self
                .read
                .iter()
                .min_by_key(|(_, m)| m.at)
                .map(|(k, _)| k.clone());
            match oldest {
                Some(k) => self.read.remove(&k),
                None => break,
            };
        }
        self.save(top)
    }

    fn save(&self, top: &Path) -> io::Result<()> {
        let Some(file) = &self.file else {
            return Ok(());
        };
        let dir = file.parent().unwrap_or(Path::new("."));
        termos_core::paths::ensure_private_dir(dir)?;
        let body = serde_json::to_vec_pretty(&OnDisk {
            checkout: top.display().to_string(),
            read: self.read.clone(),
        })?;
        // Whole or not at all.
        let tmp = file.with_extension(format!("{}.tmp", std::process::id()));
        std::fs::write(&tmp, body)?;
        std::fs::rename(&tmp, file)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marks_last_and_belong_to_a_checkout_and_a_base() {
        let state = tempfile::tempdir().expect("tempdir");
        let (a, b) = (Path::new("/p/a"), Path::new("/p/b"));
        let mut m = Marks::load(state.path(), a);
        assert_eq!(m.get("", "x.rs"), None);
        m.set(a, "", "x.rs", Some("1".into())).expect("saved");
        assert_eq!(Marks::load(state.path(), a).get("", "x.rs"), Some("1"));
        assert_eq!(Marks::load(state.path(), a).get("main", "x.rs"), None);
        assert_eq!(Marks::load(state.path(), b).get("", "x.rs"), None);
        // Two windows on one checkout keep each other's.
        let mut other = Marks::load(state.path(), a);
        m.set(a, "", "y.rs", Some("2".into())).expect("saved");
        other.set(a, "", "z.rs", Some("3".into())).expect("saved");
        let all = Marks::load(state.path(), a);
        assert_eq!(all.get("", "y.rs"), Some("2"));
        assert_eq!(all.get("", "z.rs"), Some("3"));
        other.set(a, "", "y.rs", None).expect("saved");
        assert_eq!(Marks::load(state.path(), a).get("", "y.rs"), None);
        // Not readable: none, and the next one is saved over it.
        let file = m.file.clone().expect("a file");
        std::fs::write(&file, "{ broken").expect("write");
        let mut m = Marks::load(state.path(), a);
        assert_eq!(m.get("", "x.rs"), None);
        m.set(a, "", "x.rs", Some("4".into())).expect("saved");
        assert_eq!(Marks::load(state.path(), a).get("", "x.rs"), Some("4"));
    }

    #[test]
    fn the_oldest_go_first() {
        let mut m = Marks::default();
        for i in 0..MOST + 3 {
            m.read.insert(
                key("", &format!("f{i}")),
                Mark {
                    print: String::new(),
                    at: i as u64,
                },
            );
        }
        m.set(Path::new("/p"), "", "new", Some("n".into()))
            .expect("in memory");
        assert_eq!(m.read.len(), MOST);
        assert_eq!(m.get("", "f0"), None);
        assert_eq!(m.get("", "new"), Some("n"));
    }
}
