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
//! - **Both** (`store = "auto"`, D-153): a new key goes into the keyring where
//!   one answers, else into the file. One is looked for in both, the keyring
//!   first: a shell without a keyring (ssh) makes a file, and the keys in the
//!   keyring must not be gone by that.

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

/// The keyring's side of a [`SecretStore`] (tests have one of their own).
trait Ring: Send + Sync {
    fn get(&self, name: &str) -> Result<Option<SecretString>, SecretError>;
    fn set(&self, name: &str, value: &SecretString) -> Result<(), SecretError>;
    /// Whether it was there.
    fn remove(&self, name: &str) -> Result<bool, SecretError>;
}

/// The system's own.
struct Os;

impl Ring for Os {
    fn get(&self, name: &str) -> Result<Option<SecretString>, SecretError> {
        match keyring_entry(name)?.get_password() {
            Ok(v) => Ok(Some(SecretString::from(v))),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(keyring_err(&e)),
        }
    }

    fn set(&self, name: &str, value: &SecretString) -> Result<(), SecretError> {
        keyring_entry(name)?
            .set_password(value.expose_secret())
            .map_err(|e| keyring_err(&e))
    }

    fn remove(&self, name: &str) -> Result<bool, SecretError> {
        match keyring_entry(name)?.delete_credential() {
            Ok(()) => Ok(true),
            Err(keyring::Error::NoEntry) => Ok(false),
            Err(e) => Err(keyring_err(&e)),
        }
    }
}

/// Where secrets are read and written: the keyring, the file, or both.
pub struct SecretStore {
    ring: Option<Box<dyn Ring>>,
    /// The secrets file is used.
    file: bool,
    path: PathBuf,
    unlocked: Mutex<Option<Unlocked>>,
    /// scrypt work factor (log2 N) for writing the file; `None`: age's
    /// default (about a second of work).
    work_factor: Option<u8>,
}

impl std::fmt::Debug for SecretStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretStore")
            .field("backend", &self.backend())
            .field("path", &self.path)
            .field("locked", &self.is_locked())
            .finish_non_exhaustive()
    }
}

impl SecretStore {
    /// The store `kind` names. `auto` is the keyring, when it answers, and
    /// the secrets file. Finding that out may ask the keyring service (a D-Bus
    /// call), so call this off the event loop.
    pub fn open(kind: SecretStoreKind, data_dir: &Path) -> Self {
        let path = file_path(data_dir);
        match kind {
            SecretStoreKind::Keyring => Self::with_backend(Backend::Keyring, path),
            SecretStoreKind::File => Self::with_backend(Backend::File, path),
            SecretStoreKind::Auto => {
                let ring: Option<Box<dyn Ring>> = match keyring_works() {
                    Ok(()) => Some(Box::new(Os)),
                    Err(e) => {
                        tracing::info!("using the secrets file: the keyring is not available: {e}");
                        None
                    }
                };
                Self::with(ring, true, path)
            }
        }
    }

    /// A store using `backend` alone, with the secrets file at `path`.
    pub fn with_backend(backend: Backend, path: PathBuf) -> Self {
        match backend {
            Backend::Keyring => Self::with(Some(Box::new(Os)), false, path),
            Backend::File => Self::with(None, true, path),
        }
    }

    fn with(ring: Option<Box<dyn Ring>>, file: bool, path: PathBuf) -> Self {
        Self {
            ring,
            file,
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

    /// Where a key is stored.
    pub fn backend(&self) -> Backend {
        if self.ring.is_some() {
            Backend::Keyring
        } else {
            Backend::File
        }
    }

    pub fn file(&self) -> &Path {
        &self.path
    }

    /// Whether a secrets file is there and used.
    pub fn file_exists(&self) -> bool {
        self.file && self.path.exists()
    }

    /// Whether the secrets file is there and needs [`SecretStore::unlock`]
    /// first. The keyring may have a key all the same: see
    /// [`SecretStore::needs_passphrase`].
    pub fn is_locked(&self) -> bool {
        self.file_exists() && self.lock().is_none()
    }

    /// Whether `name` cannot be read without the file's passphrase.
    pub fn needs_passphrase(&self, name: &str) -> bool {
        matches!(self.get(name), Err(SecretError::Locked))
    }

    /// Where a key that was just stored is, in the user's words: other shells
    /// may not see it.
    pub fn stored_in(&self) -> String {
        match (self.backend(), self.file) {
            (Backend::Keyring, true) if self.is_locked() => format!(
                "{}. The secrets file ({}) may have an older one of that name, which is used where \
                 no keyring answers",
                Backend::Keyring,
                self.path.display()
            ),
            (Backend::Keyring, _) => Backend::Keyring.to_string(),
            (Backend::File, _) => format!("{} ({})", Backend::File, self.path.display()),
        }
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
        self.find(name).map(|(v, _)| v)
    }

    /// The secret called `name`, and which of the two has it.
    pub fn find(&self, name: &str) -> Result<(SecretString, Backend), SecretError> {
        check_name(name)?;
        let missing = || SecretError::NotFound(name.to_owned());
        let in_ring = match &self.ring {
            Some(ring) => match ring.get(name) {
                Ok(Some(v)) => return Ok((v, Backend::Keyring)),
                Ok(None) => missing(),
                // The file may have it.
                Err(e) => e,
            },
            None => missing(),
        };
        if !self.file {
            return Err(in_ring);
        }
        let mut open = self.lock();
        self.current(&mut open)?
            .and_then(|u| u.values.get(name))
            .map(|v| SecretString::from(v.expose_secret().to_owned()))
            .map(|v| (v, Backend::File))
            .ok_or(in_ring)
    }

    /// Stores `value` as `name` (replacing any old value), and says where.
    /// The secrets file must be unlocked (or created) first when it goes
    /// there ([`SecretStore::backend`]).
    pub fn set(&self, name: &str, value: SecretString) -> Result<Backend, SecretError> {
        check_name(name)?;
        let Some(ring) = &self.ring else {
            self.set_in_file(name, value)?;
            return Ok(Backend::File);
        };
        ring.set(name, &value)?;
        // An older one in the file would be what a shell without the keyring
        // finds.
        let old = {
            let mut open = self.lock();
            self.file
                && matches!(self.current(&mut open), Ok(Some(u)) if u.values.contains_key(name))
        };
        if old && let Err(e) = self.set_in_file(name, value) {
            tracing::warn!("the secrets file keeps an older {name}: {e}");
        }
        Ok(Backend::Keyring)
    }

    fn set_in_file(&self, name: &str, value: SecretString) -> Result<(), SecretError> {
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

    /// Removes `name` wherever it is; whether it existed.
    pub fn remove(&self, name: &str) -> Result<bool, SecretError> {
        check_name(name)?;
        let from_ring = match &self.ring {
            Some(ring) => ring.remove(name)?,
            None => false,
        };
        Ok(self.file && self.remove_from_file(name)? || from_ring)
    }

    fn remove_from_file(&self, name: &str) -> Result<bool, SecretError> {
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

    /// The names in the secrets file (it must be unlocked). The keyring
    /// cannot list what it holds: `None` where there is only that.
    pub fn names(&self) -> Result<Option<Vec<String>>, SecretError> {
        if !self.file {
            return Ok(None);
        }
        let mut open = self.lock();
        let known = self.current(&mut open)?;
        Ok(Some(known.map_or_else(Vec::new, |u| {
            u.values.keys().cloned().collect()
        })))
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
pub(crate) fn private_file() -> std::fs::OpenOptions {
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
pub(crate) mod tests {
    use super::*;

    /// A store with a keyring that is in memory, and the file at `path`.
    pub(crate) fn with_a_keyring(path: PathBuf) -> SecretStore {
        let ring = std::sync::Arc::new(FakeRing::default());
        SecretStore::with(Some(Box::new(ring)), true, path)
    }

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

    /// Written with age 0.11: what the user has stored must open for ever.
    #[test]
    fn a_file_of_an_older_termos_opens() {
        let dir = tempfile::tempdir().expect("tempdir");
        let old = include_bytes!("../tests/fixtures/secrets-age-0.11.age");
        std::fs::write(dir.path().join("secrets.age"), old).expect("write");
        let st = store(dir.path());
        st.unlock(s("an old pass phrase")).expect("unlock");
        let value = |st: &SecretStore| {
            let v = st.get("fixture").expect("get");
            v.expose_secret().to_owned()
        };
        assert_eq!(value(&st), "kept-since-0.11");
        // And stays when another one is added.
        st.set("new", s("1")).expect("set");
        let again = store(dir.path());
        again.unlock(s("an old pass phrase")).expect("unlock");
        assert_eq!(value(&again), "kept-since-0.11");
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

    /// A keyring in memory; `false`: it does not answer any more.
    #[derive(Default)]
    struct FakeRing(
        Mutex<BTreeMap<String, String>>,
        std::sync::atomic::AtomicBool,
    );

    impl FakeRing {
        fn answers(&self) -> Result<(), SecretError> {
            if self.1.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(SecretError::NoKeyring("gone".into()));
            }
            Ok(())
        }
    }

    impl Ring for std::sync::Arc<FakeRing> {
        fn get(&self, name: &str) -> Result<Option<SecretString>, SecretError> {
            self.answers()?;
            Ok(self.0.lock().expect("ring").get(name).map(|v| s(v)))
        }

        fn set(&self, name: &str, value: &SecretString) -> Result<(), SecretError> {
            self.answers()?;
            let v = value.expose_secret().to_owned();
            self.0.lock().expect("ring").insert(name.to_owned(), v);
            Ok(())
        }

        fn remove(&self, name: &str) -> Result<bool, SecretError> {
            self.answers()?;
            Ok(self.0.lock().expect("ring").remove(name).is_some())
        }
    }

    /// `store = "auto"`: a shell without a keyring makes a file. The keys in
    /// the keyring are there all the same, and those of the file too.
    #[test]
    fn a_key_is_found_in_whichever_of_the_two_has_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("secrets.age");
        let ring = std::sync::Arc::new(FakeRing::default());
        let desktop = || {
            SecretStore::with(Some(Box::new(ring.clone())), true, path.clone()).with_work_factor(2)
        };
        let value = |st: &SecretStore, name: &str| {
            let v = st
                .find(name)
                .map(|(v, at)| (v.expose_secret().to_owned(), at));
            v.map_err(|e| e.to_string())
        };
        let is = |v: &str, at| Ok((v.to_owned(), at));
        let before = desktop();
        assert_eq!(before.set("one", s("1")).expect("set"), Backend::Keyring);
        assert_eq!(before.stored_in(), "the OS keyring");
        // Over ssh.
        let ssh = store(dir.path());
        ssh.create(s("pass phrase")).expect("create");
        assert_eq!(ssh.set("two", s("2")).expect("set"), Backend::File);
        assert!(ssh.stored_in().contains("secrets.age"));
        // A new process on the desktop, and the one that ran already. No
        // passphrase for what the keyring has.
        for st in [desktop(), before] {
            assert_eq!(value(&st, "one"), is("1", Backend::Keyring));
            assert!(!st.needs_passphrase("one") && st.needs_passphrase("two"));
            st.unlock(s("pass phrase")).expect("unlock");
            assert_eq!(value(&st, "two"), is("2", Backend::File));
            assert!(matches!(st.get("three"), Err(SecretError::NotFound(_))));
        }
        // New ones go where they went before the file was there. An older one
        // in the file does not stay behind.
        let st = desktop();
        assert_eq!(st.set("three", s("3")).expect("set"), Backend::Keyring);
        assert!(st.stored_in().contains("may have an older one"));
        st.unlock(s("pass phrase")).expect("unlock");
        assert_eq!(st.set("two", s("new")).expect("set"), Backend::Keyring);
        assert_eq!(value(&ssh, "two"), is("new", Backend::File));
        assert!(ssh.get("three").is_err(), "nothing else is copied there");
        // Gone is gone, from both.
        assert!(st.remove("two").expect("remove"));
        assert!(matches!(st.get("two"), Err(SecretError::NotFound(_))));
        assert!(matches!(ssh.get("two"), Err(SecretError::NotFound(_))));
        // A keyring that has stopped answering does not hide the file.
        ssh.set("two", s("2")).expect("set");
        ring.1.store(true, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(value(&st, "two"), is("2", Backend::File));
        assert!(matches!(st.get("one"), Err(SecretError::NoKeyring(_))));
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
