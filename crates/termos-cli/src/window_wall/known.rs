// SPDX-License-Identifier: GPL-3.0-or-later
//! The addresses that an agent CLI's window reaches from now on, as the user
//! said when they were asked ("Always here"), and those that a window with
//! `network = "record"` has reached. `termos agent hosts` shows them.
//!
//! Each is for one CLI in one project. No sandbox sees the file.

use std::io;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Value, json};
use termos_core::paths::{Paths, ensure_private_dir};

/// The most that are written down of what was only reached: a program can make
/// up any number.
const MOST_REACHED: usize = 500;

/// How an address came here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum How {
    /// The user said "Always here".
    Always,
    /// It was reached while everything was allowed.
    Reached,
}

impl How {
    const ALL: [(Self, &'static str); 2] = [(Self::Always, "always"), (Self::Reached, "reached")];
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    /// The project ([`project`]).
    pub(crate) folder: PathBuf,
    /// The CLI's preset: `claude`.
    pub(crate) cli: String,
    /// As a question shows it: `crates.io`, `example.com:8443`.
    pub(crate) host: String,
    /// The machine in the user's own network that they said yes to.
    pub(crate) inward: Option<IpAddr>,
    pub(crate) how: How,
}

impl Entry {
    fn read(v: &Value) -> Option<Self> {
        let text = |key: &str| v.get(key)?.as_str().map(str::to_owned);
        let how = text("how")?;
        Some(Self {
            folder: text("folder")?.into(),
            cli: text("cli")?,
            host: text("host")?,
            // One that nobody can read is no yes to all of them.
            inward: match v.get("inward") {
                None | Some(Value::Null) => None,
                Some(ip) => Some(ip.as_str()?.parse().ok()?),
            },
            how: How::ALL.iter().find(|(_, name)| *name == how)?.0,
        })
    }

    fn write(&self) -> Value {
        let how = How::ALL.iter().find(|(h, _)| *h == self.how);
        json!({
            "folder": self.folder.display().to_string(),
            "cli": self.cli,
            "host": self.host,
            "inward": self.inward,
            "how": how.map(|(_, name)| *name),
        })
    }
}

/// The project that an answer in `here` is for: the repository, whichever of
/// its worktrees that is; else the folder. Not a repository with the whole
/// home folder in it, where all others would be too.
pub(crate) fn project(here: &Path, home: Option<&Path>) -> PathBuf {
    let here = termos_ai::policy::canonical(here);
    let top = termos_core::project::repository(&here);
    let home = home.map(termos_ai::policy::canonical);
    let top = top.filter(|t| !home.is_some_and(|h| h.starts_with(t)));
    // Windows has two ways to write one.
    top.map_or(here, |t| {
        termos_ai::policy::canonical(&termos_devkit::worktrees::main_checkout(&t))
    })
}

/// A folder that stays the same one, whatever is put in its place meanwhile
/// (Linux; the walls are nowhere else).
#[derive(Debug, Clone)]
pub(crate) struct Held {
    /// The way to it, for as long as this is kept.
    pub(crate) at: PathBuf,
    _open: Option<Arc<std::fs::File>>,
}

impl Held {
    #[cfg(target_os = "linux")]
    pub(crate) fn open(dir: &Path) -> io::Result<Self> {
        use std::os::fd::AsRawFd as _;
        let open = std::fs::File::open(dir)?;
        Ok(Self {
            // The dot: the folder itself, not the link to it.
            at: format!("/proc/self/fd/{}/.", open.as_raw_fd()).into(),
            _open: Some(Arc::new(open)),
        })
    }

    /// Windows opens no folder like a file.
    #[cfg(not(target_os = "linux"))]
    pub(crate) fn open(dir: &Path) -> io::Result<Self> {
        Ok(Self {
            at: dir.to_owned(),
            _open: None,
        })
    }
}

/// The file.
#[derive(Debug, Clone)]
pub(crate) struct Known {
    dir: PathBuf,
    /// Keeps [`Known::held`]'s folder open.
    _held: Option<Held>,
}

impl Known {
    pub(crate) fn of(paths: &Paths) -> Self {
        Self {
            dir: termos_ai::sandbox::answers_about_hosts(paths),
            _held: None,
        }
    }

    /// For a window, before its program begins: that one may be able to move
    /// the folder aside (it is somewhere below the home folder) and to put
    /// another one there. This goes on with the one that is there now.
    pub(crate) fn held(paths: &Paths) -> io::Result<Self> {
        let dir = termos_ai::sandbox::answers_about_hosts(paths);
        ensure_private_dir(&dir)?;
        let held = Held::open(&dir)?;
        Ok(Self {
            dir: held.at.clone(),
            _held: Some(held),
        })
    }

    fn file(&self) -> PathBuf {
        self.dir.join("hosts.json")
    }

    /// All of them. What nobody can read allows nothing.
    pub(crate) fn all(&self) -> io::Result<Vec<Entry>> {
        let text = match std::fs::read(self.file()) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let v: Value = serde_json::from_slice(&text)?;
        let all = v.as_array().into_iter().flatten();
        Ok(all.filter_map(Entry::read).collect())
    }

    /// Whether `e` is there.
    pub(crate) fn has(&self, e: &Entry) -> bool {
        self.all().is_ok_and(|all| all.contains(e))
    }

    pub(crate) fn add(&self, e: Entry) -> io::Result<()> {
        self.change(|all| {
            let reached = all.iter().filter(|e| e.how == How::Reached).count();
            let full = e.how == How::Reached && reached >= MOST_REACHED;
            if !full && !all.contains(&e) {
                all.push(e);
            }
        })
    }

    /// Takes away those that `which` names, and returns them.
    pub(crate) fn forget(&self, which: impl Fn(&Entry) -> bool) -> io::Result<Vec<Entry>> {
        let mut gone = Vec::new();
        self.change(|all| gone = all.extract_if(.., |e| which(e)).collect())?;
        Ok(gone)
    }

    /// Several windows can do so at once.
    fn change(&self, f: impl FnOnce(&mut Vec<Entry>)) -> io::Result<()> {
        ensure_private_dir(&self.dir)?;
        let mut how = std::fs::OpenOptions::new();
        how.create(true).write(true).truncate(false);
        let lock = how.open(self.dir.join("lock"))?;
        lock.lock()?;
        let mut all = self.all()?;
        let before = all.clone();
        f(&mut all);
        if all == before {
            return Ok(());
        }
        let all: Vec<Value> = all.iter().map(Entry::write).collect();
        // For the user alone, and never half of it.
        let new = self.dir.join("new");
        write_private(&new, &format!("{:#}\n", Value::from(all)))?;
        std::fs::rename(new, self.file())
    }
}

/// Writes `text` to `file` for the user alone.
fn write_private(file: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut how = std::fs::OpenOptions::new();
    how.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        how.mode(0o600);
    }
    how.open(file)?.write_all(text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(folder: &str, cli: &str, host: &str, how: How) -> Entry {
        Entry {
            folder: folder.into(),
            cli: cli.into(),
            host: host.into(),
            inward: None,
            how,
        }
    }

    fn at(ip: [u8; 4], e: Entry) -> Entry {
        let inward = Some(ip.into());
        Entry { inward, ..e }
    }

    #[test]
    fn always_is_for_this_project_and_cli() {
        let dir = tempfile::tempdir().expect("tempdir");
        let known = Known {
            dir: dir.path().join("reach"),
            _held: None,
        };
        assert!(known.all().expect("nothing yet").is_empty());
        let one = entry("/w/app", "claude", "crates.io", How::Always);
        known.add(one.clone()).expect("written");
        known.add(one.clone()).expect("once");
        assert!(known.has(&one));
        for other in [
            entry("/w/other", "claude", "crates.io", How::Always),
            entry("/w/app", "codex", "crates.io", How::Always),
            entry("/w/app", "claude", "crates.io:8443", How::Always),
            // Where it leads is another question, and to have been there is no
            // answer.
            at([10, 0, 0, 5], one.clone()),
            entry("/w/app", "claude", "crates.io", How::Reached),
        ] {
            assert!(!known.has(&other), "{other:?}");
        }
        let two = at(
            [10, 0, 0, 5],
            entry("/w/app", "claude", "in.x", How::Always),
        );
        known.add(two.clone()).expect("written");
        assert!(known.has(&two) && !known.has(&at([10, 0, 0, 6], two.clone())));
        let gone = known.forget(|e| e.host == "crates.io").expect("forgotten");
        assert_eq!(gone, std::slice::from_ref(&one));
        assert_eq!(known.all().expect("the rest"), [two]);

        // Of what was only reached there is an end; the user's yes always fits.
        for n in 0..MOST_REACHED + 5 {
            let e = entry("/w", "claude", &format!("h{n}.example"), How::Reached);
            known.add(e).expect("written");
        }
        known.add(one.clone()).expect("written");
        assert_eq!(known.all().expect("all").len(), MOST_REACHED + 2);
        assert!(known.has(&one));

        // Nothing is thrown away that nobody can read, and it allows nothing.
        std::fs::write(known.file(), "{ half").expect("write");
        assert!(!known.has(&one) && known.add(one).is_err());
    }

    #[test]
    fn a_worktree_is_the_same_project_and_the_home_folder_is_none() {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = termos_ai::policy::canonical(dir.path());
        let app = home.join("app");
        std::fs::create_dir_all(app.join("web")).expect("mkdir");
        let git = |dir: &Path, args: &[&str]| {
            let mut c = std::process::Command::new("git");
            c.args(["-c", "user.name=a", "-c", "user.email=a@example.com"]);
            let out = c.args(args).current_dir(dir).output().expect("git");
            assert!(out.status.success(), "{out:?}");
        };
        let of = |d: &Path| project(d, Some(&home));
        assert_eq!(of(&app.join("web")), app.join("web"));
        git(&app, &["init", "-q"]);
        git(&app, &["commit", "-q", "--allow-empty", "-m", "x"]);
        let tree = home.join("trees/fix");
        let at = tree.display().to_string();
        git(&app, &["worktree", "add", "-q", "-b", "fix", &at]);
        for d in [&app, &app.join("web"), &tree] {
            assert_eq!(of(d), app, "{}", d.display());
        }
        // Settings that are kept in git.
        git(&home, &["init", "-q"]);
        let notes = home.join("notes");
        std::fs::create_dir(&notes).expect("mkdir");
        assert_eq!(of(&notes), notes);
    }
}
