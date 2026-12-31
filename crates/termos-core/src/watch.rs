// SPDX-License-Identifier: GPL-3.0-or-later
//! Config hot reload: a debounced file watcher that pokes the server.
//!
//! The parent directory is watched (not the file) so that editors that save
//! by writing a temporary file and renaming it are still noticed. The
//! watcher thread blocks in the OS (inotify/FSEvents), so it costs nothing
//! while idle.
//!
//! Not every event is a change: only a new identity, size or modification
//! time counts. (Otherwise anything reading the config, the server's own
//! reload included, could trigger a reload again, every debounce period, for
//! ever.)

use std::path::{Path, PathBuf};
use std::time::Duration;

use notify::RecursiveMode;
use notify_debouncer_mini::{DebounceEventResult, DebouncedEventBatch, Debouncer, new_debouncer};
use tokio::sync::mpsc;

/// Keeps the watcher alive; dropping it stops watching.
pub struct ConfigWatcher {
    _debouncer: Debouncer<notify::RecommendedWatcher>,
    path: PathBuf,
}

impl std::fmt::Debug for ConfigWatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConfigWatcher")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl ConfigWatcher {
    /// Watches `file`; sends `()` on `tx` (debounced) whenever it changes.
    /// Creates the parent directory if needed.
    pub fn spawn(file: &Path, tx: mpsc::UnboundedSender<()>) -> Result<Self, notify::Error> {
        let dir = file
            .parent()
            .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
        std::fs::create_dir_all(&dir).map_err(notify::Error::io)?;
        let name = file.file_name().map(ToOwned::to_owned);
        let watched = file.to_owned();
        let mut last = stamp(&watched);
        let mut debouncer = new_debouncer(
            Duration::from_millis(150),
            move |res: DebounceEventResult| {
                let maybe = match res {
                    Ok(DebouncedEventBatch::Events(events)) => {
                        events.iter().any(|e| e.path.file_name() == name.as_deref())
                    }
                    // Some events were lost: it may have been among them.
                    Ok(_) => true,
                    Err(_) => false,
                };
                if maybe {
                    // `stat` is not an event, so this cannot feed itself.
                    let now = stamp(&watched);
                    if now != last {
                        last = now;
                        // The server may have shut down; nothing to do then.
                        let _ = tx.send(());
                    }
                }
            },
        )?;
        debouncer
            .watcher()
            .watch(&dir, RecursiveMode::NonRecursive)?;
        Ok(Self {
            _debouncer: debouncer,
            path: file.to_owned(),
        })
    }
}

/// What tells one version of the file from another: its identity, size
/// and modification time (`None` when it is not there).
type Stamp = Option<(u64, u64, Option<std::time::SystemTime>)>;

fn stamp(file: &Path) -> Stamp {
    let meta = std::fs::metadata(file).ok()?;
    #[cfg(unix)]
    let id = std::os::unix::fs::MetadataExt::ino(&meta);
    #[cfg(not(unix))]
    let id = 0;
    Some((id, meta.len(), meta.modified().ok()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn notices_writes_and_renames() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("config.toml");
        std::fs::write(&file, "mouse = true\n").expect("write");
        let (tx, mut rx) = mpsc::unbounded_channel();
        let _w = ConfigWatcher::spawn(&file, tx).expect("watch");

        std::fs::write(&file, "mouse = false\n").expect("write");
        let got = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await;
        assert!(matches!(got, Ok(Some(()))), "no event after write");

        // Atomic save: write elsewhere, rename over the file.
        let tmp = dir.path().join(".config.toml.swp");
        std::fs::write(&tmp, "mouse = true\n").expect("write");
        std::fs::rename(&tmp, &file).expect("rename");
        let got = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await;
        assert!(matches!(got, Ok(Some(()))), "no event after rename");
    }

    #[tokio::test]
    async fn reading_is_not_a_change() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("config.toml");
        std::fs::write(&file, "mouse = true\n").expect("write");
        let (tx, mut rx) = mpsc::unbounded_channel();
        let _w = ConfigWatcher::spawn(&file, tx).expect("watch");
        // Others read it (`termos agent`, `termos mcp serve`, the server's
        // own reload): no event, so no reload loop.
        for _ in 0..3 {
            let _ = std::fs::read_to_string(&file).expect("read");
        }
        let got = tokio::time::timeout(Duration::from_millis(800), rx.recv()).await;
        assert!(got.is_err(), "a read was taken for a change");
        std::fs::write(&file, "mouse = false\n").expect("write");
        let got = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await;
        assert!(matches!(got, Ok(Some(()))), "no event after write");
    }
}
