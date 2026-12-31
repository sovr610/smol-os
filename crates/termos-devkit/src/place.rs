// SPDX-License-Identifier: GPL-3.0-or-later
//! One file's place in a checkout, for taking changes back (D-140).
//!
//! An agent may be at work in the checkout, and it can put a link where a
//! folder was a moment ago. So a place is reached folder by folder, each
//! opened without following a link, and what is done there is done in the
//! folder that was opened, not at a path. (Windows has no such calls in
//! Rust's library: there each folder is looked at first.)

use std::collections::BTreeMap;
use std::io::{self, Read};
use std::path::Path;
#[cfg(not(unix))]
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// What tells a file from the one that was there before.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Print {
    pub(crate) len: u64,
    /// When its content changed, in nanoseconds.
    time: i128,
    /// When anything about it did (Unix), or when it was made.
    changed: i128,
    /// Its number (Unix).
    number: u64,
    /// Its permissions (Unix).
    pub(crate) mode: u32,
}

/// What is somewhere.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Found {
    Nothing,
    File(Print),
    Link(Print),
    Folder,
    /// A pipe, a device.
    Other,
}

/// Where a path leads.
#[derive(Debug)]
pub(crate) enum Way {
    To(Place),
    /// A folder on the way is not there.
    Missing,
    /// This is on the way, and is no folder.
    Blocked(String),
}

/// A name in a folder that is a real one.
#[derive(Debug)]
pub(crate) struct Place {
    #[cfg(unix)]
    dir: std::os::fd::OwnedFd,
    #[cfg(not(unix))]
    dir: PathBuf,
    name: String,
}

/// A new file's permissions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    /// As every new file's; whether it is a program.
    New(bool),
    /// These.
    Exactly(u32),
}

/// What [`Place::put`] puts somewhere.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Body<'a> {
    /// A copy of this file.
    File(&'a Path, Mode),
    /// A link to what this file has in it.
    Link(&'a Path),
}

/// Hashes all of `from`.
pub(crate) fn feed(h: &mut impl sha2::Digest, mut from: impl Read) -> io::Result<()> {
    let mut buf = [0; 16 * 1024];
    loop {
        match from.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => h.update(&buf[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

/// Git's id of a file with this content, by the kind of id `like` is.
pub(crate) fn blob_id(len: u64, from: impl Read, like: &str) -> io::Result<String> {
    use sha2::Digest as _;
    fn hashed<D: sha2::Digest>(len: u64, from: impl Read) -> io::Result<String> {
        let mut h = D::new();
        h.update(format!("blob {len}\0"));
        feed(&mut h, from)?;
        Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
    }
    if like.len() == sha2::Sha256::output_size() * 2 {
        hashed::<sha2::Sha256>(len, from)
    } else {
        hashed::<sha1::Sha1>(len, from)
    }
}

/// Windows refuses to rename or delete a file that somebody has open, a
/// virus scanner for example: then once more, for two seconds.
pub(crate) fn patiently<T>(what: impl Fn() -> io::Result<T>) -> io::Result<T> {
    /// Rust has no name for this one.
    const SHARING_VIOLATION: i32 = 32;
    let until = Instant::now() + Duration::from_secs(2);
    loop {
        match what() {
            Err(e)
                if cfg!(windows)
                    && (e.kind() == io::ErrorKind::PermissionDenied
                        || e.raw_os_error() == Some(SHARING_VIOLATION))
                    && Instant::now() < until =>
            {
                std::thread::sleep(Duration::from_millis(50));
            }
            other => return other,
        }
    }
}

/// The ends of the names that files have for a moment: one that is being
/// written, and one that changes places with another, or was taken away.
const HALF: &str = ".tmp";
const ASIDE: &str = ".old";

fn passing_name(end: &str) -> String {
    use std::hash::{BuildHasher as _, Hasher as _};
    let n = std::hash::RandomState::new().build_hasher().finish();
    format!(".termos-{n:016x}{end}")
}

fn has_name(name: &str, end: &str) -> bool {
    name.strip_prefix(".termos-")
        .and_then(|n| n.strip_suffix(end))
        .is_some_and(|n| n.len() == 16 && n.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Whether it is a file that was not written to its end: nobody needs it.
pub(crate) fn is_half(name: &str) -> bool {
    has_name(name, HALF)
}

/// Whether it is one that was taken out of its place. It can be somebody
/// else's, written in the last moment.
pub(crate) fn is_aside(name: &str) -> bool {
    has_name(name, ASIDE)
}

impl Found {
    /// Whether it is the same one under another name: a rename changes the
    /// time at which anything about a file changed.
    fn is_still(&self, was: &Self) -> bool {
        let same = |a: &Print, b: &Print| {
            (a.len, a.time, a.number, a.mode) == (b.len, b.time, b.number, b.mode)
        };
        match (self, was) {
            (Self::File(a), Self::File(b)) | (Self::Link(a), Self::Link(b)) => same(a, b),
            _ => self == was,
        }
    }

    /// When a file, or anything about it, was changed last (Unix
    /// milliseconds).
    pub(crate) fn touched(&self) -> Option<i64> {
        match self {
            Self::File(p) | Self::Link(p) => i64::try_from(p.time.max(p.changed) / 1_000_000).ok(),
            _ => None,
        }
    }
}

impl Place {
    /// The place `path` names in `top` (with `/` between its folders).
    /// `make`: folders that are missing are made, with these permissions
    /// where there are any (by their paths, which end in `/`).
    pub(crate) fn reach(
        top: &Path,
        path: &str,
        make: Option<&BTreeMap<String, u32>>,
    ) -> io::Result<Way> {
        let (folders, name) = match path.rsplit_once('/') {
            Some((f, n)) => (f, n),
            None => ("", path),
        };
        let mut dir = Self::open_top(top)?;
        let mut so_far = String::new();
        for part in folders.split('/').filter(|p| !p.is_empty()) {
            so_far.push_str(part);
            so_far.push('/');
            let next = match (Self::step(&dir, part), make) {
                (Err(e), Some(modes)) if e.kind() == io::ErrorKind::NotFound => {
                    Self::make_folder(&dir, part, modes.get(&so_far).copied())?;
                    Self::step(&dir, part)
                }
                (next, _) => next,
            };
            dir = match next {
                Ok(Some(d)) => d,
                Ok(None) => {
                    so_far.pop();
                    return Ok(Way::Blocked(so_far));
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Way::Missing),
                Err(e) => return Err(e),
            };
        }
        Ok(Way::To(Self {
            dir,
            name: name.to_owned(),
        }))
    }

    /// Git's id of what was `found` here, of the kind that `like` is. `None`:
    /// it is no file, or was changed while it was read.
    pub(crate) fn id(&self, found: &Found, like: &str) -> io::Result<Option<String>> {
        let id = match found {
            // (No more than that: it may grow faster than it is read.)
            Found::File(p) => blob_id(p.len, self.read()?.take(p.len), like)?,
            Found::Link(_) => {
                let to = self.link()?;
                blob_id(to.len() as u64, to.as_slice(), like)?
            }
            _ => return Ok(None),
        };
        Ok((self.find()? == *found).then_some(id))
    }

    /// Whether what was `found` here has the content that `id` is git's id
    /// of.
    pub(crate) fn holds(&self, found: &Found, id: &str) -> io::Result<bool> {
        Ok(self.id(found, id)?.as_deref() == Some(id))
    }

    /// Another name in the same folder, for a moment.
    fn aside(&self, end: &str) -> io::Result<Self> {
        Ok(Self {
            #[cfg(unix)]
            dir: self.dir.try_clone()?,
            #[cfg(not(unix))]
            dir: self.dir.clone(),
            name: passing_name(end),
        })
    }

    /// Puts something here in one step. Over what was `found` here, which
    /// must still be there as it was, or where nothing is. `false`: it is
    /// not so any more, and it stays as it is.
    pub(crate) fn put(&self, body: Body<'_>, found: &Found) -> io::Result<bool> {
        let new = self.aside(HALF)?;
        let write = || -> io::Result<bool> {
            match body {
                Body::File(from, mode) => new.write(from, mode)?,
                Body::Link(from) => new.write_link(&std::fs::read(from)?)?,
            }
            Ok(self.find()? == *found)
        };
        let done = match write() {
            Ok(true) if *found == Found::Nothing => new.move_to_free(self),
            Ok(true) => return self.replace(new, found),
            other => other,
        };
        if !matches!(done, Ok(true)) {
            let _ = new.remove();
        }
        done
    }

    /// Puts what is at `new` here, over what was `found`. The two change
    /// places, and only then it is certain what was here: somebody can have
    /// written it a moment ago.
    fn replace(&self, new: Self, found: &Found) -> io::Result<bool> {
        let undone = |new: &Self, e: io::Error| {
            let _ = new.remove();
            // Nothing is here any more.
            if e.kind() == io::ErrorKind::NotFound {
                Ok(false)
            } else {
                Err(e)
            }
        };
        // Should TermOS be ended now, that name says what it can be.
        let whole = self.aside(ASIDE)?;
        if let Err(e) = new.move_over(&whole) {
            return undone(&new, e);
        }
        let new = whole;
        let ours = match new.find() {
            Ok(f) => f,
            Err(e) => return undone(&new, e),
        };
        match new.swap(self) {
            Ok(Some(())) => {}
            // This disk cannot do it: then it was looked at last.
            Ok(None) => {
                return match new.move_over(self) {
                    Ok(()) => Ok(true),
                    Err(e) => undone(&new, e),
                };
            }
            Err(e) => return undone(&new, e),
        }
        if new.find()?.is_still(found) {
            let _ = new.remove();
            return Ok(true);
        }
        // Somebody else's: back with it. When they have removed what is here
        // by now, they want none of it.
        if let Err(e) = new.swap(self) {
            return if e.kind() == io::ErrorKind::NotFound {
                undone(&new, e)
            } else {
                Err(e)
            };
        }
        if new.find()?.is_still(&ours) {
            let _ = new.remove();
            return Ok(false);
        }
        // They wrote here once more in between: that is the last word, and
        // nobody has a copy of the one before.
        let _ = new.swap(self);
        Err(self.two_versions(&new))
    }

    /// Removes what was `found` here. `false`: that is not here any more, and
    /// what is stays.
    pub(crate) fn remove_found(&self, found: &Found) -> io::Result<bool> {
        if *found == Found::Nothing || self.find()? != *found {
            return Ok(false);
        }
        self.take_away(found)
    }

    /// Gives it another name, and only then it is certain what it is.
    fn take_away(&self, found: &Found) -> io::Result<bool> {
        let aside = self.aside(ASIDE)?;
        match self.move_over(&aside) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            moved => moved?,
        }
        if aside.find()?.is_still(found) {
            return match aside.remove() {
                Ok(()) => Ok(true),
                Err(e) => {
                    let _ = aside.move_to_free(self);
                    Err(e)
                }
            };
        }
        // Somebody else's, written a moment ago.
        if aside.move_to_free(self)? {
            Ok(false)
        } else {
            Err(self.two_versions(&aside))
        }
    }

    fn two_versions(&self, other: &Self) -> io::Error {
        io::Error::other(format!(
            "it was written twice just now: the version before the last is in {}, beside it",
            other.name
        ))
    }
}

#[cfg(unix)]
mod sys {
    use std::os::fd::OwnedFd;

    use rustix::fs::{AtFlags, FileType, Mode as Bits, OFlags};

    use super::{Found, Path, Place, Print, io};

    const FOLDER: OFlags = OFlags::RDONLY
        .union(OFlags::DIRECTORY)
        .union(OFlags::NOFOLLOW)
        .union(OFlags::CLOEXEC);

    /// The numbers have other types on other systems.
    #[allow(clippy::unnecessary_cast, clippy::useless_conversion)]
    fn print(s: &rustix::fs::Stat) -> Print {
        let nanos = |s: i128, n: i128| s * 1_000_000_000 + n;
        Print {
            len: u64::try_from(s.st_size).unwrap_or_default(),
            time: nanos(s.st_mtime as i128, s.st_mtime_nsec as i128),
            changed: nanos(s.st_ctime as i128, s.st_ctime_nsec as i128),
            number: s.st_ino as u64,
            mode: (s.st_mode as u32) & 0o7777,
        }
    }

    impl Place {
        pub(super) fn open_top(top: &Path) -> io::Result<OwnedFd> {
            let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
            Ok(rustix::fs::open(top, flags, Bits::empty())?)
        }

        /// The folder `name` in `dir`; `None` when it is something else.
        pub(super) fn step(dir: &OwnedFd, name: &str) -> io::Result<Option<OwnedFd>> {
            match rustix::fs::openat(dir, name, FOLDER, Bits::empty()) {
                Ok(d) => Ok(Some(d)),
                Err(rustix::io::Errno::NOTDIR | rustix::io::Errno::LOOP) => Ok(None),
                Err(e) => Err(e.into()),
            }
        }

        pub(super) fn make_folder(dir: &OwnedFd, name: &str, mode: Option<u32>) -> io::Result<()> {
            // Whoever makes it writes into it.
            let mode = mode.map_or(0o777, |m| m & 0o777 | 0o700);
            match rustix::fs::mkdirat(dir, name, Bits::from_raw_mode(mode as _)) {
                Err(e) if e != rustix::io::Errno::EXIST => Err(e.into()),
                _ => Ok(()),
            }
        }

        pub(crate) fn find(&self) -> io::Result<Found> {
            let s = match rustix::fs::statat(&self.dir, &self.name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(s) => s,
                Err(rustix::io::Errno::NOENT) => return Ok(Found::Nothing),
                Err(e) => return Err(e.into()),
            };
            Ok(match FileType::from_raw_mode(s.st_mode) {
                FileType::RegularFile => Found::File(print(&s)),
                FileType::Symlink => Found::Link(print(&s)),
                FileType::Directory => Found::Folder,
                _ => Found::Other,
            })
        }

        pub(super) fn read(&self) -> io::Result<std::fs::File> {
            // One that became a pipe meanwhile does not hold this up.
            let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
            Ok(rustix::fs::openat(&self.dir, &self.name, flags, Bits::empty())?.into())
        }

        pub(super) fn link(&self) -> io::Result<Vec<u8>> {
            Ok(rustix::fs::readlinkat(&self.dir, &self.name, Vec::new())?.into_bytes())
        }

        pub(super) fn write(&self, from: &Path, mode: super::Mode) -> io::Result<()> {
            let flags =
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            // The system takes the user's umask off a new file's.
            let first = match mode {
                super::Mode::New(false) => 0o666,
                super::Mode::New(true) => 0o777,
                super::Mode::Exactly(_) => 0o600,
            };
            let fd = rustix::fs::openat(&self.dir, &self.name, flags, Bits::from_raw_mode(first))?;
            let mut to = std::fs::File::from(fd);
            io::copy(&mut std::fs::File::open(from)?, &mut to)?;
            if let super::Mode::Exactly(m) = mode {
                use std::os::unix::fs::PermissionsExt as _;
                to.set_permissions(std::fs::Permissions::from_mode(m & 0o777))?;
            }
            Ok(())
        }

        pub(super) fn write_link(&self, to: &[u8]) -> io::Result<()> {
            Ok(rustix::fs::symlinkat(to, &self.dir, &self.name)?)
        }

        pub(super) fn move_over(&self, to: &Self) -> io::Result<()> {
            Ok(rustix::fs::renameat(
                &self.dir, &self.name, &to.dir, &to.name,
            )?)
        }

        /// Lets the two change places in one step; `None` when that cannot be
        /// done here.
        pub(super) fn swap(&self, with: &Self) -> io::Result<Option<()>> {
            #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
            {
                use rustix::io::Errno;
                let flags = rustix::fs::RenameFlags::EXCHANGE;
                match rustix::fs::renameat_with(&self.dir, &self.name, &with.dir, &with.name, flags)
                {
                    // Not every file system can do it.
                    Err(Errno::INVAL | Errno::NOSYS | Errno::NOTSUP) => Ok(None),
                    done => Ok(Some(done?)),
                }
            }
            #[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
            {
                let _ = with;
                Ok(None)
            }
        }

        /// Renames it to where nothing is; `false` when something is there.
        pub(super) fn move_to_free(&self, to: &Self) -> io::Result<bool> {
            #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
            {
                use rustix::io::Errno;
                let flags = rustix::fs::RenameFlags::NOREPLACE;
                match rustix::fs::renameat_with(&self.dir, &self.name, &to.dir, &to.name, flags) {
                    Ok(()) => return Ok(true),
                    Err(Errno::EXIST) => return Ok(false),
                    // Not every file system can do it.
                    Err(Errno::INVAL | Errno::NOSYS | Errno::NOTSUP) => {}
                    Err(e) => return Err(e.into()),
                }
            }
            // A second name does not replace anything either.
            match rustix::fs::linkat(&self.dir, &self.name, &to.dir, &to.name, AtFlags::empty()) {
                Ok(()) => {
                    self.remove()?;
                    Ok(true)
                }
                Err(rustix::io::Errno::EXIST) => Ok(false),
                // Nor can every one do that: then it was looked at last.
                Err(_) if to.find()? == Found::Nothing => {
                    self.move_over(to)?;
                    Ok(true)
                }
                Err(_) => Ok(false),
            }
        }

        pub(crate) fn remove(&self) -> io::Result<()> {
            self.remove_now()
        }

        pub(crate) fn remove_now(&self) -> io::Result<()> {
            Ok(rustix::fs::unlinkat(
                &self.dir,
                &self.name,
                AtFlags::empty(),
            )?)
        }

        /// Removes the folder here; an error when there is something in it.
        pub(crate) fn remove_folder(&self) -> io::Result<()> {
            Ok(rustix::fs::unlinkat(
                &self.dir,
                &self.name,
                AtFlags::REMOVEDIR,
            )?)
        }
    }
}

#[cfg(not(unix))]
mod sys {
    use std::time::SystemTime;

    use super::{Found, Path, PathBuf, Place, Print, io, patiently};

    fn print(m: &std::fs::Metadata) -> Print {
        let nanos = |t: io::Result<SystemTime>| {
            t.ok()
                .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos().cast_signed())
        };
        Print {
            len: m.len(),
            time: nanos(m.modified()),
            changed: nanos(m.created()),
            number: 0,
            mode: 0,
        }
    }

    impl Place {
        fn path(&self) -> PathBuf {
            self.dir.join(&self.name)
        }

        pub(super) fn open_top(top: &Path) -> io::Result<PathBuf> {
            Ok(top.to_owned())
        }

        pub(super) fn step(dir: &Path, name: &str) -> io::Result<Option<PathBuf>> {
            let next = dir.join(name);
            let m = std::fs::symlink_metadata(&next)?;
            Ok((m.is_dir() && !m.is_symlink()).then_some(next))
        }

        pub(super) fn make_folder(dir: &Path, name: &str, _mode: Option<u32>) -> io::Result<()> {
            match std::fs::create_dir(dir.join(name)) {
                Err(e) if e.kind() != io::ErrorKind::AlreadyExists => Err(e),
                _ => Ok(()),
            }
        }

        pub(crate) fn find(&self) -> io::Result<Found> {
            let m = match std::fs::symlink_metadata(self.path()) {
                Ok(m) => m,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Found::Nothing),
                Err(e) => return Err(e),
            };
            Ok(if m.is_symlink() {
                Found::Link(print(&m))
            } else if m.is_dir() {
                Found::Folder
            } else if m.is_file() {
                Found::File(print(&m))
            } else {
                Found::Other
            })
        }

        pub(super) fn read(&self) -> io::Result<std::fs::File> {
            std::fs::File::open(self.path())
        }

        pub(super) fn link(&self) -> io::Result<Vec<u8>> {
            // As git keeps it.
            let to = std::fs::read_link(self.path())?;
            Ok(to.to_string_lossy().replace('\\', "/").into_bytes())
        }

        pub(super) fn write(&self, from: &Path, _mode: super::Mode) -> io::Result<()> {
            let mut to = std::fs::File::create_new(self.path())?;
            io::copy(&mut std::fs::File::open(from)?, &mut to)?;
            Ok(())
        }

        #[cfg(windows)]
        pub(super) fn write_link(&self, to: &[u8]) -> io::Result<()> {
            let to = String::from_utf8_lossy(to).replace('/', "\\");
            if self.dir.join(&to).is_dir() {
                std::os::windows::fs::symlink_dir(to, self.path())
            } else {
                std::os::windows::fs::symlink_file(to, self.path())
            }
        }

        #[cfg(not(windows))]
        pub(super) fn write_link(&self, _to: &[u8]) -> io::Result<()> {
            Err(io::ErrorKind::Unsupported.into())
        }

        pub(super) fn move_over(&self, to: &Self) -> io::Result<()> {
            patiently(|| std::fs::rename(self.path(), to.path()))
        }

        /// Windows has no such step.
        pub(super) fn swap(&self, _with: &Self) -> io::Result<Option<()>> {
            Ok(None)
        }

        /// Renames it to where nothing is; `false` when something is there.
        pub(super) fn move_to_free(&self, to: &Self) -> io::Result<bool> {
            // A rename replaces what is there; a second name does not.
            match std::fs::hard_link(self.path(), to.path()) {
                Ok(()) => {
                    self.remove()?;
                    Ok(true)
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(false),
                // A link, or a disk without second names: it was looked at
                // last.
                Err(_) if to.find()? == Found::Nothing => {
                    self.move_over(to)?;
                    Ok(true)
                }
                Err(_) => Ok(false),
            }
        }

        pub(crate) fn remove(&self) -> io::Result<()> {
            patiently(|| self.remove_now())
        }

        /// Without waiting, where there are many and any will do.
        pub(crate) fn remove_now(&self) -> io::Result<()> {
            match std::fs::remove_file(self.path()) {
                // A link to a folder.
                Err(e) if matches!(self.find(), Ok(Found::Link(_))) => {
                    std::fs::remove_dir(self.path()).map_err(|_| e)
                }
                other => other,
            }
        }

        /// Removes the folder here; an error when there is something in it.
        pub(crate) fn remove_folder(&self) -> io::Result<()> {
            std::fs::remove_dir(self.path())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn place(top: &Path, path: &str) -> Place {
        match Place::reach(top, path, None).expect("reached") {
            Way::To(p) => p,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn nothing_is_replaced_that_was_not_expected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let top = dir.path();
        std::fs::write(top.join("a"), "a\n").expect("write");
        std::fs::write(top.join("b"), "b\n").expect("write");
        let (a, b) = (place(top, "a"), place(top, "b"));
        // Somebody put it there in the last moment.
        assert!(!a.move_to_free(&b).expect("asked"));
        assert_eq!(std::fs::read(top.join("b")).expect("read"), b"b\n");
        assert_eq!(std::fs::read(top.join("a")).expect("read"), b"a\n");
        assert!(a.move_to_free(&place(top, "c")).expect("asked"));
        assert_eq!(a.find().expect("looked"), Found::Nothing);
        assert_eq!(std::fs::read(top.join("c")).expect("read"), b"a\n");
        for (end, is, other) in [
            (
                HALF,
                is_half as fn(&str) -> bool,
                is_aside as fn(&str) -> bool,
            ),
            (ASIDE, is_aside, is_half),
        ] {
            let name = passing_name(end);
            assert!(is(&name) && !other(&name));
            assert!(!is(&format!(".termos-notes{end}")));
        }
        // By content, not by size and time.
        let was = b.find().expect("looked");
        let id = blob_id(2, &b"b\n"[..], &"0".repeat(40)).expect("an id");
        assert_eq!(id, "61780798228d17af2d34fce4cfbdf35556832472");
        assert_eq!(b.holds(&was, &id).ok(), Some(true));
        assert_eq!(b.holds(&was, &id.replace('6', "7")).ok(), Some(false));
        assert_eq!(b.holds(&Found::Nothing, &id).ok(), Some(false));
    }

    /// It was looked at, and then somebody wrote it: on Windows and on disks
    /// that cannot let two files change places, a rename still replaces it.
    #[test]
    fn what_came_after_the_last_look_stays() {
        let dir = tempfile::tempdir().expect("tempdir");
        let top = dir.path();
        let from = top.join("from");
        std::fs::write(&from, "undone").expect("write");
        let p = place(top, "x");
        let read = || std::fs::read_to_string(top.join("x")).ok();
        let files = || std::fs::read_dir(top).expect("list").count();
        std::fs::write(top.join("x"), "one").expect("write");
        let found = p.find().expect("looked");
        std::fs::write(top.join("x"), "another").expect("write");
        assert!(!p.take_away(&found).expect("tried"));
        assert_eq!((read().as_deref(), files()), (Some("another"), 2));
        let new = || {
            let new = p.aside(HALF).expect("a name");
            new.write(&from, Mode::New(false)).expect("written");
            new
        };
        if cfg!(any(target_os = "linux", target_vendor = "apple")) {
            assert!(!p.replace(new(), &found).expect("tried"));
            assert_eq!((read().as_deref(), files()), (Some("another"), 2));
        }
        // As it was found, it goes.
        let found = p.find().expect("looked");
        assert!(p.replace(new(), &found).expect("tried"));
        assert_eq!((read().as_deref(), files()), (Some("undone"), 2));
        let found = p.find().expect("looked");
        assert!(p.remove_found(&found).expect("tried"));
        assert_eq!((read(), files()), (None, 1));
        // It was removed meanwhile: nothing comes back.
        assert!(!p.take_away(&found).expect("tried"));
        assert!(!p.replace(new(), &found).expect("tried") || cfg!(windows));
    }

    /// Somebody writes the file all the time, and each version is either
    /// seen before it is replaced or removed, or still there.
    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    #[test]
    fn what_is_written_in_the_last_moment_is_not_lost() {
        use std::collections::HashSet;
        use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
        for removes in [false, true] {
            let dir = tempfile::tempdir().expect("tempdir");
            let top = dir.path();
            let (from, x, y) = (top.join("from"), top.join("x"), top.join("y"));
            std::fs::write(&from, "undone").expect("write");
            std::fs::write(&x, "0").expect("write");
            let done = AtomicBool::new(false);
            let (written, seen) = std::thread::scope(|t| {
                let writer = t.spawn(|| {
                    // Which version was not there any more when the next one
                    // came.
                    let mut gone = Vec::new();
                    let mut n = 0u32;
                    while !done.load(Relaxed) {
                        // It can be away for a moment, and come back.
                        let there =
                            || std::fs::read_to_string(&x).is_ok_and(|is| is == n.to_string());
                        if !(0..20).any(|_| {
                            there() || {
                                std::thread::sleep(Duration::from_micros(100));
                                false
                            }
                        }) {
                            gone.push(n.to_string());
                        }
                        n += 1;
                        std::fs::write(&y, n.to_string()).expect("write");
                        std::fs::rename(&y, &x).expect("rename");
                    }
                    gone
                });
                let p = place(top, "x");
                let mut seen = HashSet::new();
                let until = Instant::now() + Duration::from_secs(1);
                while Instant::now() < until {
                    let found = p.find().expect("looked");
                    let Found::File(print) = &found else { continue };
                    let mut is = String::new();
                    let read = p.read().map(|f| f.take(print.len).read_to_string(&mut is));
                    let same = read.is_ok() && p.find().expect("looked") == found;
                    if !same || is == "undone" {
                        continue;
                    }
                    let gone = if removes {
                        p.remove_found(&found)
                    } else {
                        p.put(Body::File(&from, Mode::New(false)), &found)
                    };
                    if gone.unwrap_or(false) {
                        seen.insert(is);
                    }
                }
                done.store(true, Relaxed);
                (writer.join().expect("joined"), seen)
            });
            let aside: HashSet<String> = std::fs::read_dir(top)
                .expect("list")
                .flatten()
                .filter(|e| is_aside(&e.file_name().to_string_lossy()))
                .filter_map(|e| std::fs::read_to_string(e.path()).ok())
                .collect();
            let lost: Vec<_> = written
                .iter()
                .filter(|n| !seen.contains(*n) && !aside.contains(*n))
                .collect();
            assert!(!seen.is_empty() && lost.is_empty(), "{removes}: {lost:?}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_file_that_somebody_has_open_is_waited_for() {
        use std::os::windows::fs::OpenOptionsExt as _;
        let dir = tempfile::tempdir().expect("tempdir");
        let (from, x) = (dir.path().join("from"), dir.path().join("x"));
        std::fs::write(&from, "new").expect("write");
        for replace in [true, false] {
            std::fs::write(&x, "x").expect("write");
            let p = place(dir.path(), "x");
            let found = p.find().expect("looked");
            // Others may read it, and nothing else.
            let open = std::fs::File::options().read(true).share_mode(1).open(&x);
            let open = open.expect("open");
            std::thread::scope(|t| {
                t.spawn(move || {
                    std::thread::sleep(Duration::from_millis(300));
                    drop(open);
                });
                if replace {
                    let done = p.put(Body::File(&from, Mode::New(false)), &found);
                    assert!(done.expect("replaced"));
                } else {
                    p.remove().expect("removed");
                }
            });
            assert_eq!(x.exists(), replace);
        }
    }

    /// Something writes into it faster than it is read here: after the look
    /// it is a terabyte longer (with nothing in it, so it takes no room).
    #[cfg(unix)]
    #[test]
    fn a_file_that_grows_is_not_read_for_ever() {
        let dir = tempfile::tempdir().expect("tempdir");
        let log = std::fs::File::create(dir.path().join("log")).expect("create");
        log.set_len(1 << 20).expect("a megabyte");
        let p = place(dir.path(), "log");
        let was = p.find().expect("looked");
        log.set_len(1 << 40).expect("a terabyte");
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || tx.send(p.holds(&was, &"0".repeat(40)).ok()));
        let held = rx.recv_timeout(Duration::from_secs(60));
        assert_eq!(held, Ok(Some(false)), "read as long as it grew");
    }

    /// Nor when it comes between the last look and the rename.
    #[test]
    fn a_file_made_at_the_same_time_wins_or_is_not_made() {
        let dir = tempfile::tempdir().expect("tempdir");
        let top = dir.path();
        let from = top.join("from");
        std::fs::write(&from, "old").expect("write");
        let to = place(top, "x");
        for _ in 0..if cfg!(windows) { 50 } else { 3000 } {
            let start = std::sync::Barrier::new(2);
            let (put, made) = std::thread::scope(|t| {
                let user = t.spawn(|| {
                    start.wait();
                    // About as long as writing the other one.
                    for _ in 0..20 {
                        if std::fs::exists(top.join("y")).is_ok_and(|y| y) {
                            break;
                        }
                    }
                    std::fs::File::create_new(top.join("x")).is_ok()
                });
                start.wait();
                let put = to.put(Body::File(&from, Mode::New(false)), &Found::Nothing);
                (put.expect("tried"), user.join().expect("joined"))
            });
            assert!(put != made, "one of them has it");
            std::fs::remove_file(top.join("x")).expect("remove");
        }
        assert_eq!(std::fs::read_dir(top).expect("list").count(), 1);
    }

    #[test]
    fn folders_are_made_where_they_are_missing_and_nowhere_else() {
        let dir = tempfile::tempdir().expect("tempdir");
        let top = dir.path().join("top");
        std::fs::create_dir(&top).expect("mkdir");
        std::fs::write(top.join("file"), "x").expect("write");
        let make = Some(&BTreeMap::new());
        let blocked = |r| matches!(r, Ok(Way::Blocked(by)) if by == "file");
        assert!(blocked(Place::reach(&top, "file/x/y", make)));
        assert!(matches!(
            Place::reach(&top, "a/b/c", None),
            Ok(Way::Missing)
        ));
        assert!(matches!(Place::reach(&top, "a/b/c", make), Ok(Way::To(_))));
        assert!(top.join("a/b").is_dir() && !top.join("a/b/c").exists());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dir.path(), top.join("out")).expect("link");
            assert!(matches!(
                Place::reach(&top, "out/x/y", make),
                Ok(Way::Blocked(_))
            ));
            assert!(!dir.path().join("x").exists());
        }
    }
}
