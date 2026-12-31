// SPDX-License-Identifier: GPL-3.0-or-later
//! Says that something goes on for a checkout, for as long as a process
//! holds a file: also after a crash nobody has to clean up. The project's
//! checks ([`crate::checks`]) and who follows its pull request
//! ([`crate::follow`]) say so.

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::checks::hex;

use crate::worktrees;

/// The name of the files about the checkout whose top folder is `top`, and
/// that folder without links.
pub(crate) fn id_of(top: &Path) -> (String, PathBuf) {
    use sha2::Digest as _;
    let top = worktrees::canonical(top);
    let id = hex(
        &sha2::Sha256::digest(top.as_os_str().as_encoded_bytes()),
        16,
    );
    (id, top)
}

/// For as long as this is there, the file is held.
#[derive(Debug)]
pub struct Held {
    file: std::fs::File,
}

impl Drop for Held {
    fn drop(&mut self) {
        // Closing it is not enough: a program that another thread is just
        // starting has a copy until it runs, and would hold the lock on.
        let _ = self.file.unlock();
    }
}

/// Holds `file`; `None` when somebody does already.
pub fn hold(file: &Path) -> io::Result<Option<Held>> {
    termos_core::paths::ensure_private_dir(file.parent().unwrap_or(Path::new(".")))?;
    let held = std::fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(file)?;
    // Again for a moment: [`since`] may be looking.
    for _ in 0..20 {
        match held.try_lock() {
            Ok(()) => {
                // Since when, for those who look.
                held.set_modified(std::time::SystemTime::now())?;
                return Ok(Some(Held { file: held }));
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(std::fs::TryLockError::Error(e)) => return Err(e),
        }
    }
    Ok(None)
}

/// Holds `file` once nobody else does: it waits, and costs nothing meanwhile.
pub fn wait_for(file: &Path) -> io::Result<Held> {
    termos_core::paths::ensure_private_dir(file.parent().unwrap_or(Path::new(".")))?;
    let held = std::fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(file)?;
    held.lock()?;
    Ok(Held { file: held })
}

/// Since when `file` is held (Unix milliseconds); `None`: nobody holds it.
pub fn since(file: &Path) -> Option<i64> {
    let file = std::fs::File::open(file).ok()?;
    match file.try_lock_shared() {
        Err(std::fs::TryLockError::WouldBlock) => {}
        Ok(()) => {
            // As in [`Held`]'s end.
            let _ = file.unlock();
            return None;
        }
        Err(std::fs::TryLockError::Error(_)) => return None,
    }
    let since = file.metadata().ok()?.modified().ok()?;
    let since = since.duration_since(std::time::UNIX_EPOCH).ok()?;
    i64::try_from(since.as_millis()).ok()
}

/// Writes `body` to `file` whole or not at all.
pub fn write_whole(file: &Path, body: &[u8]) -> io::Result<()> {
    termos_core::paths::ensure_private_dir(file.parent().unwrap_or(Path::new(".")))?;
    let tmp = file.with_extension(format!("{}.tmp", std::process::id()));
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, file)
}
