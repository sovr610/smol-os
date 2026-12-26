// SPDX-License-Identifier: GPL-3.0-or-later
//! API keys: the OS keyring, or an age file locked with a passphrase
//! (D-017, D-058).
//!
//! Values are [`SecretString`]s from the moment they are read: their
//! `Debug` output is redacted, and they are wiped when dropped. They are
//! never logged, written to the config, to snapshots or to audit records.
//!
//! - **Keyring:** service `termos`, one entry per name (Secret Service on
//!   Linux, Keychain on macOS, Credential Manager on Windows). Keyring
//!   calls may block (D-Bus), so callers run them off the event loop.
//! - **File:** `<data>/secrets.age`, an age v1 file encrypted to a
//!   passphrase (scrypt), holding a JSON map of names to values. It is
//!   unlocked once, and its values stay in memory for the life of the
//!   process. The server, its windows and `termos secret` in a pane all use
//!   it: each looks before it reads or writes whether another has changed
//!   it, and writes under a lock (`secrets.lock`).

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use termos_core::config::agents::{SecretStoreKind, valid_secret_name};

/// The keyring service name entries are kept under.
pub const KEYRING_SERVICE: &str = "termos";

/// How long another TermOS may take to write the file: a second or two for
/// each that waits.
const BUSY: Duration = Duration::from_secs(30);

/// The secrets file in TermOS's data folder.
pub fn file_path(data_dir: &Path) -> PathBuf {
    data_dir.join("secrets.age")
}

/// Why a secret could not be read or written.
#[derive(Debug, thiserror::Error)]
pub enum SecretError {
    #[error("no secret named `{0}`: store it with `termos secret set {0}`")]
    NotFound(String),
    #[error("the secrets file is locked: enter its passphrase")]
    Locked,
    #[error("there is no secrets file yet: `termos secret set <name>` creates one")]
    NoFile,
    #[error("wrong passphrase for the secrets file")]
    BadPassphrase,
    #[error("invalid secret name `{0}`: use letters, digits, `.`, `-` and `_`")]
    BadName(String),
    #[error("the OS keyring is not available: {0}")]
    NoKeyring(String),
    #[error("keyring: {0}")]
    Keyring(String),
    #[error("{}: {message}", path.display())]
    File { path: PathBuf, message: String },
}

/// Which store a [`SecretStore`] uses after `auto` is resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Keyring,
    File,
}

impl std::fmt::Display for Backend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Keyring => "the OS keyring",
            Self::File => "the secrets file",
        })
    }
}

/// The decrypted secrets file.
struct Unlocked {
    passphrase: SecretString,
    values: BTreeMap<String, SecretString>,
    /// The file they are from, as it was: encrypting makes it another each
    /// time, whatever its size and time say.
    sealed: Vec<u8>,
}

#[derive(Serialize, Deserialize)]
struct FileBody {
    version: u32,
    secrets: BTreeMap<String, String>,
}

/// Where secrets are read and written.
pub struct SecretStore {
    backend: Backend,
    path: PathBuf,
    unlocked: Mutex<Option<Unlocked>>,
    /// scrypt work factor (log2 N) for writing the file; `None`: age's
    /// default (about a second of work).
    work_factor: Option<u8>,
}

impl std::fmt::Debug for SecretStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretStore")
            .field("backend", &self.backend)
            .field("path", &self.path)
            .field("locked", &self.is_locked())
            .finish_non_exhaustive()
    }
}

impl SecretStore {
    /// The store `kind` names. `auto` is the secrets file if it exists,
    /// else the keyring when it answers, else the file. Resolving `auto`
    /// may ask the keyring service (a D-Bus call), so call this off the
    /// event loop.
    pub fn open(kind: SecretStoreKind, data_dir: &Path) -> Self {
        let path = file_path(data_dir);
        let backend = match kind {
            SecretStoreKind::Keyring => Backend::Keyring,
            SecretStoreKind::File => Backend::File,
            SecretStoreKind::Auto if path.exists() => Backend::File,
            SecretStoreKind::Auto => match keyring_works() {
                Ok(()) => Backend::Keyring,
                Err(e) => {
                    tracing::info!("using the secrets file: the keyring is not available: {e}");
                    Backend::File
                }
            },
        };
        Self::with_backend(backend, path)
    }

    /// A store using `backend`, with the secrets file at `path`.
    pub fn with_backend(backend: Backend, path: PathBuf) -> Self {
        Self {
            backend,
            path,
            unlocked: Mutex::new(None),
            work_factor: None,
        }
    }

    /// Writes the file with a cheaper scrypt work factor (tests).
    #[must_use]
    pub fn with_work_factor(mut self, log_n: u8) -> Self {
        self.work_factor = Some(log_n);
        self
    }

    pub fn backend(&self) -> Backend {
        self.backend
    }

    pub fn file(&self) -> &Path {
        &self.path
    }

    /// Whether the secrets file exists.
    pub fn file_exists(&self) -> bool {
        self.path.exists()
    }

    /// Whether reading needs [`SecretStore::unlock`] first.
    pub fn is_locked(&self) -> bool {
        self.backend == Backend::File && self.file_exists() && self.lock().is_none()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Unlocked>> {
        // A panic while holding the lock leaves plain data behind.
        self.unlocked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The file as it is now, still encrypted.
    fn sealed(&self) -> Result<Option<Vec<u8>>, SecretError> {
        match std::fs::read(&self.path) {
            Ok(b) => Ok(Some(b)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(self.file_err(e)),
        }
    }

    /// What the file holds now, also when another TermOS has written it
    /// since. `None`: there is no file.
    fn current<'a>(
        &self,
        open: &'a mut Option<Unlocked>,
    ) -> Result<Option<&'a mut Unlocked>, SecretError> {
        let Some(sealed) = self.sealed()? else {
            *open = None;
            return Ok(None);
        };
        let Some(known) = open.as_mut() else {
            return Err(SecretError::Locked);
        };
        if known.sealed != sealed {
            match decrypt(&sealed, &known.passphrase) {
                Ok(values) => {
                    known.values = values;
                    known.sealed = sealed;
                }
                // It was made anew, with another passphrase.
                Err(DecryptFailure::Passphrase) => {
                    *open = None;
                    return Err(SecretError::Locked);
                }
                Err(DecryptFailure::Other(e)) => return Err(self.file_err(e)),
            }
        }
        Ok(open.as_mut())
    }

    /// Waits until nobody else writes the file, and keeps the others waiting
    /// as long as what it gives back is there.
    fn hold(&self) -> Result<Option<std::fs::File>, SecretError> {
        let path = self.path.with_extension("lock");
        if let Some(dir) = path.parent() {
            create_private_dir(dir).map_err(|e| self.file_err(e))?;
        }
        let file = private_file().open(&path).map_err(|e| self.file_err(e))?;
        let until = Instant::now() + BUSY;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Some(file)),
                Err(std::fs::TryLockError::WouldBlock) if Instant::now() < until => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(std::fs::TryLockError::WouldBlock) => {
                    return Err(self.file_err("another TermOS is writing it; try again"));
                }
                // Some network folders have no locks. A key that cannot be
                // stored there at all would be worse.
                Err(std::fs::TryLockError::Error(e)) => {
                    tracing::warn!("cannot lock {}: {e}", path.display());
                    return Ok(None);
                }
            }
        }
    }

    /// Unlocks the secrets file with its passphrase.
    pub fn unlock(&self, passphrase: SecretString) -> Result<(), SecretError> {
        let sealed = self.sealed()?.ok_or(SecretError::NoFile)?;
        let values = decrypt(&sealed, &passphrase).map_err(|e| match e {
            DecryptFailure::Passphrase => SecretError::BadPassphrase,
            DecryptFailure::Other(message) => self.file_err(message),
        })?;
        *self.lock() = Some(Unlocked {
            passphrase,
            values,
            sealed,
        });
        Ok(())
    }

    /// Creates an empty secrets file locked with `passphrase` (and
    /// unlocks it). Refuses to replace an existing file.
    pub fn create(&self, passphrase: SecretString) -> Result<(), SecretError> {
        let _held = self.hold()?;
        if self.path.exists() {
            return Err(self.file_err("already exists"));
        }
        let values = BTreeMap::new();
        let sealed = self.write_file(&values, &passphrase)?;
        *self.lock() = Some(Unlocked {
            passphrase,
            values,
            sealed,
        });
        Ok(())
    }

    /// Forgets the decrypted file (the next read needs the passphrase).
    pub fn relock(&self) {
        *self.lock() = None;
    }

    /// The secret called `name`.
    pub fn get(&self, name: &str) -> Result<SecretString, SecretError> {
        check_name(name)?;
        match self.backend {
            Backend::Keyring => {
                let entry = keyring_entry(name)?;
                match entry.get_password() {
                    Ok(v) => Ok(SecretString::from(v)),
                    Err(keyring::Error::NoEntry) => Err(SecretError::NotFound(name.to_owned())),
                    Err(e) => Err(keyring_err(&e)),
                }
            }
            Backend::File => {
                let mut open = self.lock();
                self.current(&mut open)?
                    .and_then(|u| u.values.get(name))
                    .map(|v| SecretString::from(v.expose_secret().to_owned()))
                    .ok_or_else(|| SecretError::NotFound(name.to_owned()))
            }
        }
    }

    /// Stores `value` as `name` (replacing any old value). The file store
    /// must be unlocked (or created) first.
    pub fn set(&self, name: &str, value: SecretString) -> Result<(), SecretError> {
        check_name(name)?;
        match self.backend {
            Backend::Keyring => keyring_entry(name)?
                .set_password(value.expose_secret())
                .map_err(|e| keyring_err(&e)),
            Backend::File => {
                let mut open = self.lock();
                // Not worth waiting for.
                if self.current(&mut open)?.is_none() {
                    return Err(SecretError::NoFile);
                }
                let _held = self.hold()?;
                let known = self.current(&mut open)?.ok_or(SecretError::NoFile)?;
                let old = known.values.insert(name.to_owned(), value);
                match self.write_file(&known.values, &known.passphrase) {
                    Ok(sealed) => known.sealed = sealed,
                    Err(e) => {
                        // Keep memory and disk the same.
                        match old {
                            Some(v) => known.values.insert(name.to_owned(), v),
                            None => known.values.remove(name),
                        };
                        return Err(e);
                    }
                }
                Ok(())
            }
        }
    }

    /// Removes `name`; whether it existed.
    pub fn remove(&self, name: &str) -> Result<bool, SecretError> {
        check_name(name)?;
        match self.backend {
            Backend::Keyring => match keyring_entry(name)?.delete_credential() {
                Ok(()) => Ok(true),
                Err(keyring::Error::NoEntry) => Ok(false),
                Err(e) => Err(keyring_err(&e)),
            },
            Backend::File => {
                let mut open = self.lock();
                if self.current(&mut open)?.is_none() {
                    return Ok(false);
                }
                let _held = self.hold()?;
                let Some(known) = self.current(&mut open)? else {
                    return Ok(false);
                };
                let Some(old) = known.values.remove(name) else {
                    return Ok(false);
                };
                match self.write_file(&known.values, &known.passphrase) {
                    Ok(sealed) => known.sealed = sealed,
                    Err(e) => {
                        known.values.insert(name.to_owned(), old);
                        return Err(e);
                    }
                }
                Ok(true)
            }
        }
    }

    /// The names in the secrets file (it must be unlocked). The keyring
    /// cannot list what it holds: `None`.
    pub fn names(&self) -> Result<Option<Vec<String>>, SecretError> {
        match self.backend {
            Backend::Keyring => Ok(None),
            Backend::File => {
                let mut open = self.lock();
                let known = self.current(&mut open)?;
                Ok(Some(known.map_or_else(Vec::new, |u| {
                    u.values.keys().cloned().collect()
                })))
            }
        }
    }

    /// Writes the file, for whoever holds it ([`Self::hold`]), and gives back
    /// what is in it now.
    fn write_file(
        &self,
        values: &BTreeMap<String, SecretString>,
        passphrase: &SecretString,
    ) -> Result<Vec<u8>, SecretError> {
        let body = FileBody {
            version: 1,
            secrets: values
                .iter()
                .map(|(k, v)| (k.clone(), v.expose_secret().to_owned()))
                .collect(),
        };
        let json = SecretString::from(
            serde_json::to_string(&body).map_err(|e| self.file_err(e.to_string()))?,
        );
        let bytes = encrypt(
            json.expose_secret().as_bytes(),
            passphrase,
            self.work_factor,
        )
        .map_err(|e| self.file_err(e))?;
        write_private(&self.path, &bytes).map_err(|e| self.file_err(e))?;
        Ok(bytes)
    }

    fn file_err(&self, e: impl std::fmt::Display) -> SecretError {
        SecretError::File {
            path: self.path.clone(),
            message: e.to_string(),
        }
    }
}

fn check_name(name: &str) -> Result<(), SecretError> {
    if valid_secret_name(name) {
        Ok(())
    } else {
        Err(SecretError::BadName(name.to_owned()))
    }
}

fn keyring_entry(name: &str) -> Result<keyring::Entry, SecretError> {
    keyring::Entry::new(KEYRING_SERVICE, name).map_err(|e| match e {
        keyring::Error::NoDefaultStore => SecretError::NoKeyring(store_problem()),
        e => keyring_err(&e),
    })
}

fn store_problem() -> String {
    match keyring::Entry::store_status() {
        Ok(()) => "no store".into(),
        Err(e) => e.to_string(),
    }
}

fn keyring_err(e: &keyring::Error) -> SecretError {
    match e {
        keyring::Error::NoStorageAccess(_) | keyring::Error::NoDefaultStore => {
            SecretError::NoKeyring(e.to_string())
        }
        e => SecretError::Keyring(e.to_string()),
    }
}

/// Whether the keyring answers (a missing probe entry is an answer).
fn keyring_works() -> Result<(), SecretError> {
    match keyring_entry(".termos-probe")?.get_password() {
        Ok(_) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(keyring_err(&e)),
    }
}

enum DecryptFailure {
    Passphrase,
    Other(String),
}

fn decrypt(
    bytes: &[u8],
    passphrase: &SecretString,
) -> Result<BTreeMap<String, SecretString>, DecryptFailure> {
    let other = |e: &dyn std::fmt::Display| DecryptFailure::Other(e.to_string());
    let decryptor = age::Decryptor::new_buffered(bytes).map_err(|e| other(&e))?;
    if !decryptor.is_scrypt() {
        return Err(DecryptFailure::Other(
            "not a passphrase-encrypted age file".into(),
        ));
    }
    let identity =
        age::scrypt::Identity::new(SecretString::from(passphrase.expose_secret().to_owned()));
    let mut reader = decryptor
        .decrypt(std::iter::once(&identity as &dyn age::Identity))
        .map_err(|e| match e {
            age::DecryptError::DecryptionFailed | age::DecryptError::NoMatchingKeys => {
                DecryptFailure::Passphrase
            }
            e => other(&e),
        })?;
    let mut plain = Vec::new();
    reader.read_to_end(&mut plain).map_err(|e| other(&e))?;
    let plain = SecretString::from(
        String::from_utf8(plain).map_err(|_| DecryptFailure::Other("not UTF-8".into()))?,
    );
    let body: FileBody = serde_json::from_str(plain.expose_secret())
        .map_err(|_| DecryptFailure::Other("not a TermOS secrets file".into()))?;
    if body.version != 1 {
        return Err(DecryptFailure::Other(format!(
            "secrets file version {} is newer than this TermOS",
            body.version
        )));
    }
    Ok(body
        .secrets
        .into_iter()
        .map(|(k, v)| (k, SecretString::from(v)))
        .collect())
}

fn encrypt(
    plain: &[u8],
    passphrase: &SecretString,
    work_factor: Option<u8>,
) -> Result<Vec<u8>, String> {
    let mut recipient =
        age::scrypt::Recipient::new(SecretString::from(passphrase.expose_secret().to_owned()));
    if let Some(log_n) = work_factor {
        recipient.set_work_factor(log_n);
    }
    let encryptor =
        age::Encryptor::with_recipients(std::iter::once(&recipient as &dyn age::Recipient))
            .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    let mut writer = encryptor.wrap_output(&mut out).map_err(|e| e.to_string())?;
    writer.write_all(plain).map_err(|e| e.to_string())?;
    writer.finish().map_err(|e| e.to_string())?;
    Ok(out)
}

/// Writes `bytes` to `path` atomically, readable only by us (0600 in a
/// 0700 folder on Unix).
pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| std::io::Error::other("no parent folder"))?;
    create_private_dir(dir)?;
    let tmp = dir.join(format!(
        ".{}.tmp{}",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("file"),
        std::process::id()
    ));
    let write = || {
        let mut f = private_file().truncate(true).open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()
    };
    write()
        .and_then(|()| std::fs::rename(&tmp, path))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })
}

/// To open a file for writing that is readable only by us where it is new.
fn private_file() -> std::fs::OpenOptions {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts
}

/// Creates `dir` (and its parents) with mode 0700 on Unix.
pub(crate) fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(dir: &Path) -> SecretStore {
        SecretStore::with_backend(Backend::File, dir.join("secrets.age")).with_work_factor(2)
    }

    fn s(v: &str) -> SecretString {
        SecretString::from(v.to_owned())
    }

    #[test]
    fn file_store_round_trip() {
        let dir = tempfile::tempdir().expect("tempdir");
        let st = store(dir.path());
        assert!(matches!(st.set("a", s("1")), Err(SecretError::NoFile)));
        st.create(s("pass phrase")).expect("create");
        st.set("anthropic", s("sk-ant-canary")).expect("set");
        st.set("openai", s("sk-other")).expect("set");
        assert_eq!(
            st.get("anthropic").expect("get").expose_secret(),
            "sk-ant-canary"
        );
        assert_eq!(
            st.names().expect("names"),
            Some(vec!["anthropic".into(), "openai".into()])
        );

        // A fresh store sees the file, locked; a wrong passphrase fails.
        let again = store(dir.path());
        assert!(again.is_locked());
        assert!(matches!(again.get("anthropic"), Err(SecretError::Locked)));
        assert!(matches!(
            again.unlock(s("nope")),
            Err(SecretError::BadPassphrase)
        ));
        again.unlock(s("pass phrase")).expect("unlock");
        assert_eq!(
            again.get("openai").expect("get").expose_secret(),
            "sk-other"
        );
        assert!(again.remove("openai").expect("remove"));
        assert!(!again.remove("openai").expect("gone"));
        assert!(matches!(again.get("openai"), Err(SecretError::NotFound(_))));
        assert!(matches!(
            again.get("bad/name"),
            Err(SecretError::BadName(_))
        ));

        // On disk it is an age file: no value in the clear.
        let raw = std::fs::read(dir.path().join("secrets.age")).expect("file");
        assert!(raw.starts_with(b"age-encryption.org/v1"));
        assert!(!raw.windows(6).any(|w| w == b"canary"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join("secrets.age"))
                .expect("meta")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert!(st.create(s("x")).is_err(), "never replaces a file");
    }

    /// The server has the file open while a key is stored in a pane.
    #[test]
    fn a_key_stored_elsewhere_is_there_at_once_and_stays() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (server, pane) = (store(dir.path()), store(dir.path()));
        let is = |st: &SecretStore, name: &str| {
            let v = st.get(name).map(|v| v.expose_secret().to_owned());
            v.map_err(|e| e.to_string())
        };
        server.create(s("pass phrase")).expect("create");
        server.set("one", s("first")).expect("set");
        pane.unlock(s("pass phrase")).expect("unlock");
        pane.set("two", s("second")).expect("set");
        assert_eq!(is(&server, "two").as_deref(), Ok("second"));
        // As long as the old one.
        pane.set("one", s("other")).expect("set");
        assert_eq!(is(&server, "one").as_deref(), Ok("other"));
        // The server writes: nothing of the pane's goes.
        server.set("three", s("third")).expect("set");
        assert_eq!(is(&pane, "one").as_deref(), Ok("other"));
        assert_eq!(is(&pane, "two").as_deref(), Ok("second"));
        let all = server.names().expect("names").expect("a file");
        assert_eq!(all, ["one", "three", "two"]);
        // What was removed there does not come back from here.
        assert!(pane.remove("two").expect("remove"));
        assert!(!server.remove("two").expect("gone"));
        server.set("three", s("3")).expect("set");
        assert_eq!(
            pane.names().expect("names").expect("a file"),
            ["one", "three"]
        );
    }

    #[test]
    fn a_wrong_passphrase_does_no_harm() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("secrets.age");
        let old = store(dir.path());
        old.create(s("the first")).expect("create");
        old.set("k", s("v")).expect("set");
        let before = std::fs::read(&file).expect("file");
        assert!(matches!(
            old.unlock(s("nope")),
            Err(SecretError::BadPassphrase)
        ));
        assert_eq!(old.get("k").expect("still open").expose_secret(), "v");
        assert_eq!(std::fs::read(&file).expect("file"), before);

        // The user starts anew. What is still in memory somewhere does not
        // come back, and does not go over the new file.
        std::fs::remove_file(&file).expect("remove");
        assert!(matches!(old.get("k"), Err(SecretError::NotFound(_))));
        old.unlock(s("the first")).expect_err("no file");
        let new = store(dir.path());
        let stale = store(dir.path());
        std::fs::write(&file, &before).expect("write");
        stale.unlock(s("the first")).expect("unlock");
        std::fs::remove_file(&file).expect("remove");
        new.create(s("the second")).expect("create");
        new.set("n", s("new")).expect("set");
        assert!(matches!(stale.set("k", s("v2")), Err(SecretError::Locked)));
        assert!(matches!(stale.get("k"), Err(SecretError::Locked)));
        assert!(stale.is_locked());
        assert_eq!(new.get("n").expect("get").expose_secret(), "new");
        assert_eq!(new.names().expect("names"), Some(vec!["n".into()]));
        // One that cannot be read is no reason to write over it either.
        std::fs::write(&file, b"age-encryption.org/v1\nbroken").expect("write");
        assert!(matches!(
            new.set("n", s("x")),
            Err(SecretError::File { .. })
        ));
        assert!(std::fs::read(&file).expect("file").ends_with(b"broken"));
    }

    /// Nothing to ask a passphrase for.
    #[test]
    fn a_file_that_is_not_there_is_not_locked() {
        let dir = tempfile::tempdir().expect("tempdir");
        let st = store(dir.path());
        assert!(!st.is_locked());
        assert!(matches!(st.get("k"), Err(SecretError::NotFound(_))));
        store(dir.path()).create(s("pass phrase")).expect("create");
        assert!(st.is_locked());
    }

    /// Whoever can open the lock can keep everybody else from writing.
    #[cfg(unix)]
    #[test]
    fn others_cannot_open_the_lock() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        store(dir.path()).create(s("pass phrase")).expect("create");
        let lock = std::fs::metadata(dir.path().join("secrets.lock")).expect("lock");
        assert_eq!(lock.permissions().mode() & 0o777, 0o600);
    }

    /// The disk is full: what was there stays, and nothing half written.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_failed_write_changes_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let st = store(dir.path());
        st.create(s("pass phrase")).expect("create");
        st.set("k", s("v")).expect("set");
        let file = dir.path().join("secrets.age");
        let before = std::fs::read(&file).expect("file");
        let tmp = format!(".secrets.age.tmp{}", std::process::id());
        std::os::unix::fs::symlink("/dev/full", dir.path().join(&tmp)).expect("symlink");
        assert!(matches!(st.set("k", s("w")), Err(SecretError::File { .. })));
        assert_eq!(st.get("k").expect("get").expose_secret(), "v");
        assert_eq!(std::fs::read(&file).expect("file"), before);
        assert!(dir.path().join(&tmp).symlink_metadata().is_err());
        st.set("k", s("w")).expect("room again");
    }

    /// Runs again as other processes, which store their keys at once; in each
    /// of them two threads do, each with a store of its own.
    #[test]
    fn several_at_once_lose_nothing() {
        const DIR: &str = "TERMOS_TEST_SECRETS";
        const WHO: &str = "TERMOS_TEST_SECRETS_WHO";
        const KEYS: usize = 4;
        let write = |dir: &Path, who: String| {
            let st = store(dir);
            st.unlock(s("pass phrase")).expect("unlock");
            for n in 0..KEYS {
                st.set(&format!("{who}-{n}"), s(&who)).expect("set");
            }
        };
        if let Some(dir) = std::env::var_os(DIR) {
            let who = std::env::var(WHO).expect("who");
            std::thread::scope(|t| {
                for i in 0..2 {
                    let (dir, who) = (Path::new(&dir), format!("{who}{i}"));
                    t.spawn(move || write(dir, who));
                }
            });
            return;
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let here = store(dir.path());
        here.create(s("pass phrase")).expect("create");
        let me = std::env::current_exe().expect("this test");
        let others: Vec<_> = (0..4)
            .map(|i| {
                std::process::Command::new(&me)
                    .args(["--exact", "secrets::tests::several_at_once_lose_nothing"])
                    .env(DIR, dir.path())
                    .env(WHO, format!("p{i}"))
                    .stdout(std::process::Stdio::null())
                    .spawn()
                    .expect("spawn")
            })
            .collect();
        for mut o in others {
            assert!(o.wait().expect("wait").success());
        }
        let all = here.names().expect("names").expect("a file");
        assert_eq!(all.len(), 4 * 2 * KEYS, "{all:?}");
        assert_eq!(here.get("p31-3").expect("get").expose_secret(), "p31");
    }

    #[test]
    fn debug_never_shows_values() {
        let dir = tempfile::tempdir().expect("tempdir");
        let st = store(dir.path());
        st.create(s("pp")).expect("create");
        st.set("k", s("sk-ant-canary")).expect("set");
        let shown = format!("{st:?} {:?}", st.get("k").expect("get"));
        assert!(!shown.contains("canary"), "{shown}");
    }
}
