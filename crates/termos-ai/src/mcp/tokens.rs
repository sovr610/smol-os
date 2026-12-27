// SPDX-License-Identifier: GPL-3.0-or-later
//! Where sign-ins to MCP servers are kept (D-161).
//!
//! - **The tokens** are a secret like any other (D-017): one entry
//!   `mcp.<server>` in the secret store, with the address it is for and the
//!   endpoints that renew it. Another address finds none.
//! - **Who is signed in** stands in `<state>/mcp`, without anything secret: so
//!   nobody is asked for the passphrase of the secrets file for a server they
//!   never signed in to.
//! - **A lock** for each server: a service may take a renewal token only once,
//!   and two windows must not both use it.

use std::fs::TryLockError;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};

use crate::secrets::{Backend, SecretError, SecretStore, private_file, write_private};

/// The most a value may have in Windows' Credential Manager, with room to
/// spare: 2,560 bytes of UTF-16.
const WINDOWS: usize = 1_200;
/// How long another window may take for a renewal.
const BUSY: Duration = Duration::from_secs(60);

/// A sign-in to one server.
#[derive(Clone)]
pub struct Entry {
    /// The server's address in the config.
    pub url: String,
    /// The one its tokens are for, as the service says it.
    pub resource: String,
    pub endpoints: Endpoints,
    pub client: Client,
    /// The rights that were asked for.
    pub scopes: Vec<String>,
    pub tokens: Tokens,
}

/// The service that gives the tokens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Endpoints {
    pub issuer: String,
    pub authorize: String,
    pub token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoke: Option<String>,
    /// It takes a client's secret in the body, and not in a header.
    #[serde(default)]
    pub secret_in_body: bool,
}

/// What TermOS is called there.
#[derive(Clone)]
pub struct Client {
    pub id: String,
    pub secret: Option<SecretString>,
    /// The address on this computer to which the browser comes back.
    pub redirect: String,
    /// TermOS registered itself; otherwise the id is from the config.
    pub registered: bool,
    /// The rights it registered for: some services give it no others.
    pub scopes: Vec<String>,
}

#[derive(Clone)]
pub struct Tokens {
    pub access: SecretString,
    pub refresh: Option<SecretString>,
    /// Seconds since 1970: a little before it ends, so that it does not on its
    /// way.
    pub until: Option<u64>,
}

impl std::fmt::Debug for Entry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Entry")
            .field("url", &self.url)
            .field("issuer", &self.endpoints.issuer)
            .finish_non_exhaustive()
    }
}

/// [`Entry`] as it is stored.
#[derive(Serialize, Deserialize)]
struct Stored {
    v: u32,
    url: String,
    resource: String,
    endpoints: Endpoints,
    client: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    client_secret: Option<String>,
    redirect: String,
    registered: bool,
    registered_for: Vec<String>,
    scopes: Vec<String>,
    access: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    refresh: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    until: Option<u64>,
}

impl Entry {
    fn stored(&self) -> Option<SecretString> {
        let plain = |s: &Option<SecretString>| s.as_ref().map(|s| s.expose_secret().to_owned());
        let stored = Stored {
            v: 1,
            url: self.url.clone(),
            resource: self.resource.clone(),
            endpoints: self.endpoints.clone(),
            client: self.client.id.clone(),
            client_secret: plain(&self.client.secret),
            redirect: self.client.redirect.clone(),
            registered: self.client.registered,
            registered_for: self.client.scopes.clone(),
            scopes: self.scopes.clone(),
            access: self.tokens.access.expose_secret().to_owned(),
            refresh: plain(&self.tokens.refresh),
            until: self.tokens.until,
        };
        serde_json::to_string(&stored).ok().map(SecretString::from)
    }

    fn of(text: &SecretString) -> Option<Self> {
        let s: Stored = serde_json::from_str(text.expose_secret()).ok()?;
        (s.v == 1).then(|| Self {
            url: s.url,
            resource: s.resource,
            endpoints: s.endpoints,
            client: Client {
                id: s.client,
                secret: s.client_secret.map(SecretString::from),
                redirect: s.redirect,
                registered: s.registered,
                scopes: s.registered_for,
            },
            scopes: s.scopes,
            tokens: Tokens {
                access: s.access.into(),
                refresh: s.refresh.map(SecretString::from),
                until: s.until,
            },
        })
    }
}

impl Tokens {
    pub(super) fn is_fresh(&self) -> bool {
        self.until.is_none_or(|u| u > now())
    }
}

pub(super) fn now() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |d| d.as_secs())
}

/// That somebody is signed in to a server: what may be known without the
/// tokens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mark {
    /// Two names can be one file (`Files`, `files`).
    name: String,
    pub url: String,
    /// The host of the page where they signed in.
    pub host: String,
    /// Seconds since 1970.
    pub since: u64,
    /// TermOS renews it by itself.
    pub renews: bool,
    /// Otherwise: when it ends, where the service says so.
    pub until: Option<u64>,
    /// The rights that were asked for.
    pub scopes: Vec<String>,
    /// The service did not renew it.
    #[serde(default)]
    pub ended: bool,
    /// Another one for each sign-in.
    pub id: String,
}

impl Mark {
    /// Only the user can go on.
    pub fn is_over(&self) -> bool {
        self.ended || self.until.is_some_and(|u| u <= now())
    }
}

/// The head of an entry that is in several pieces.
#[derive(Serialize, Deserialize)]
struct Head {
    /// Which of the two places the pieces are in.
    place: char,
    pieces: usize,
    /// Each piece begins with it.
    id: String,
}

/// The sign-ins of this computer. Its calls may wait for the keyring or for
/// another TermOS, so they are made off the event loop.
pub struct SignIns {
    dir: PathBuf,
    store: Arc<SecretStore>,
    /// The longest value the store takes, in units of UTF-16.
    most: Option<usize>,
}

/// Held: no other TermOS changes the sign-in to this server.
#[derive(Debug)]
pub(super) struct Held(#[allow(dead_code)] Option<std::fs::File>);

impl std::fmt::Debug for SignIns {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SignIns")
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
}

/// Whether a sign-in to a server of this name can be kept: its pieces are
/// called `mcp.<name>.a1`, so no point may be in it.
pub fn can_keep(name: &str) -> bool {
    let fits = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_');
    (1..=40).contains(&name.len()) && name.chars().all(fits)
}

/// The secret with the sign-in to `name`.
pub fn secret_name(name: &str) -> String {
    format!("mcp.{name}")
}

fn random_id() -> String {
    let mut random = [0u8; 8];
    let _ = getrandom::fill(&mut random);
    random.iter().map(|b| format!("{b:02x}")).collect()
}

/// `text` in pieces of at most `most` units of UTF-16.
fn pieces(text: &str, most: usize) -> Vec<String> {
    let mut out = vec![String::new()];
    let mut long = 0;
    for c in text.chars() {
        if long + c.len_utf16() > most {
            out.push(String::new());
            long = 0;
        }
        long += c.len_utf16();
        if let Some(last) = out.last_mut() {
            last.push(c);
        }
    }
    out
}

impl SignIns {
    pub fn new(state_dir: &Path, store: Arc<SecretStore>) -> Self {
        // The other systems' keyrings have no such limit, and some ask the
        // user about each value.
        let most = (cfg!(windows) && store.backend() == Backend::Keyring).then_some(WINDOWS);
        Self {
            dir: folder(state_dir),
            store,
            most,
        }
    }

    /// With values as short as Windows wants them (tests).
    #[cfg(test)]
    fn in_pieces(mut self) -> Self {
        self.most = Some(WINDOWS);
        self
    }

    pub fn store(&self) -> &SecretStore {
        &self.store
    }

    fn path(&self, name: &str, what: &str) -> PathBuf {
        path(&self.dir, name, what)
    }

    /// The sign-in to the server `name` at `url`. One to another address is
    /// none.
    pub fn load(&self, name: &str, url: &str) -> Result<Option<Entry>, SecretError> {
        Ok(self.load_any(name)?.filter(|e| e.url == url))
    }

    /// The same, to whichever address it is.
    pub fn load_any(&self, name: &str) -> Result<Option<Entry>, SecretError> {
        let text = match self.read(name)? {
            Read::Nothing => return Ok(None),
            Read::Whole(text) => text,
            // Somebody else is writing it just now.
            Read::Torn => {
                let _held = self.hold(name)?;
                match self.read(name)? {
                    Read::Whole(text) => text,
                    Read::Nothing | Read::Torn => return Ok(None),
                }
            }
        };
        let entry = Entry::of(&text);
        if entry.is_none() {
            tracing::warn!("the sign-in to the MCP server {name} cannot be read");
        }
        Ok(entry)
    }

    fn find(&self, name: &str) -> Result<Option<SecretString>, SecretError> {
        match self.store.get(name) {
            Ok(s) => Ok(Some(s)),
            Err(SecretError::NotFound(_) | SecretError::NoFile) => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn read(&self, name: &str) -> Result<Read, SecretError> {
        let name = secret_name(name);
        let Some(text) = self.find(&name)? else {
            return Ok(Read::Nothing);
        };
        let Ok(head) = serde_json::from_str::<Head>(text.expose_secret()) else {
            return Ok(Read::Whole(text));
        };
        let mut whole = String::new();
        for n in 1..=head.pieces {
            let piece = self.find(&format!("{name}.{}{n}", head.place))?;
            let piece = piece.as_ref().map(|p| p.expose_secret());
            let Some(piece) = piece.and_then(|p| p.strip_prefix(&head.id)) else {
                return Ok(Read::Torn);
            };
            whole.push_str(piece);
        }
        Ok(Read::Whole(whole.into()))
    }

    /// Stores it, while `_held` keeps the others away.
    pub(super) fn save(&self, name: &str, entry: &Entry, _held: &Held) -> Result<(), SecretError> {
        let secret = secret_name(name);
        let text = entry.stored().ok_or_else(|| SecretError::File {
            path: self.dir.clone(),
            message: "the sign-in cannot be written".into(),
        })?;
        let text = text.expose_secret();
        let before = self.head(&secret)?;
        match self.most {
            Some(most) if text.encode_utf16().count() > most => {
                // The old pieces stay until the head names the new ones: who
                // stops in the middle has the old sign-in still.
                let place = match &before {
                    Some(h) if h.place == 'a' => 'b',
                    _ => 'a',
                };
                let id = random_id();
                let pieces = pieces(text, most - id.len());
                for (n, piece) in (1..).zip(&pieces) {
                    let piece = SecretString::from(format!("{id}{piece}"));
                    self.store.set(&format!("{secret}.{place}{n}"), piece)?;
                }
                let head = Head {
                    place,
                    pieces: pieces.len(),
                    id,
                };
                let head = serde_json::to_string(&head).unwrap_or_default();
                self.store.set(&secret, head.into())?;
            }
            _ => {
                self.store.set(&secret, text.to_owned().into())?;
            }
        }
        self.remove_pieces(&secret, before);
        Ok(())
    }

    fn head(&self, secret: &str) -> Result<Option<Head>, SecretError> {
        let text = match self.find(secret) {
            // It is not in the keyring, and goes there: the passphrase of the
            // file is not needed for that.
            Err(SecretError::Locked) if self.store.backend() == Backend::Keyring => None,
            text => text?,
        };
        Ok(text.and_then(|t| serde_json::from_str(t.expose_secret()).ok()))
    }

    fn remove_pieces(&self, secret: &str, head: Option<Head>) {
        let Some(head) = head else { return };
        for n in 1..=head.pieces {
            match self.store.remove(&format!("{secret}.{}{n}", head.place)) {
                Ok(_) => {}
                // It is gone from the keyring, where its head was.
                Err(SecretError::Locked) if self.store.backend() == Backend::Keyring => {}
                Err(e) => tracing::warn!("a piece of an old sign-in stays: {e}"),
            }
        }
    }

    /// Forgets the sign-in; whether there was one.
    fn remove(&self, name: &str, _held: &Held) -> Result<bool, SecretError> {
        let secret = secret_name(name);
        let head = self.head(&secret)?;
        // The keyring is asked first. A file from another time, which is
        // locked, does not keep it from being forgotten there.
        let in_keyring = matches!(self.store.find(&secret), Ok((_, Backend::Keyring)));
        let there = match self.store.remove(&secret) {
            Err(SecretError::Locked) if in_keyring => true,
            there => there?,
        };
        self.remove_pieces(&secret, head);
        Ok(there)
    }

    /// Waits until no other TermOS works on the sign-in to `name`.
    pub(super) fn hold(&self, name: &str) -> Result<Held, SecretError> {
        let path = self.path(name, "lock");
        let err = |message: String| SecretError::File {
            path: path.clone(),
            message,
        };
        crate::secrets::create_private_dir(&self.dir).map_err(|e| err(e.to_string()))?;
        let file = private_file().open(&path).map_err(|e| err(e.to_string()))?;
        let until = Instant::now() + BUSY;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Held(Some(file))),
                Err(TryLockError::WouldBlock) if Instant::now() < until => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(TryLockError::WouldBlock) => {
                    return Err(err("another TermOS is renewing this sign-in".into()));
                }
                // As for the secrets file: some network folders have no locks.
                Err(TryLockError::Error(e)) => {
                    tracing::warn!("cannot lock {}: {e}", path.display());
                    return Ok(Held(None));
                }
            }
        }
    }

    /// [`mark`] of this one.
    pub fn mark(&self, name: &str) -> Option<Mark> {
        read_mark(&self.path(name, "json"), name)
    }

    /// Keeps a new sign-in, in the place of an older one.
    pub fn keep(&self, name: &str, entry: &Entry) -> Result<(), SecretError> {
        let held = self.hold(name)?;
        self.save(name, entry, &held)?;
        self.signed_in(name, entry).map_err(|e| SecretError::File {
            path: self.path(name, "json"),
            message: e.to_string(),
        })
    }

    /// Forgets the sign-in to `name`; whether there was one.
    pub fn forget(&self, name: &str) -> Result<bool, SecretError> {
        let held = self.hold(name)?;
        self.forget_held(name, &held)
    }

    /// The same, for who has the lock.
    pub(super) fn forget_held(&self, name: &str, held: &Held) -> Result<bool, SecretError> {
        let there = self.remove(name, held)?;
        self.unmark(name).map_err(|e| SecretError::File {
            path: self.path(name, "json"),
            message: e.to_string(),
        })?;
        Ok(there)
    }

    /// Notes that the user is signed in to `name`.
    pub(super) fn signed_in(&self, name: &str, entry: &Entry) -> std::io::Result<()> {
        let renews = entry.tokens.refresh.is_some();
        self.write_mark(&Mark {
            name: name.to_owned(),
            url: entry.url.clone(),
            host: super::address::host(&entry.endpoints.authorize).unwrap_or_default(),
            since: now(),
            renews,
            until: entry.tokens.until.filter(|_| !renews),
            scopes: entry.scopes.clone(),
            ended: false,
            id: random_id(),
        })
    }

    /// Notes that the sign-in to `name` is over: the service said so.
    pub(super) fn has_ended(&self, name: &str) {
        let Some(mut mark) = self.mark(name).filter(|m| !m.ended) else {
            return;
        };
        mark.ended = true;
        if let Err(e) = self.write_mark(&mark) {
            tracing::warn!("cannot note that a sign-in has ended: {e}");
        }
    }

    fn write_mark(&self, mark: &Mark) -> std::io::Result<()> {
        let text = serde_json::to_vec_pretty(mark)?;
        write_private(&self.path(&mark.name, "json"), &text)
    }

    /// Forgets that anybody was signed in to `name`.
    fn unmark(&self, name: &str) -> std::io::Result<()> {
        match std::fs::remove_file(self.path(name, "json")) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

pub(crate) fn folder(state_dir: &Path) -> PathBuf {
    state_dir.join("mcp")
}

/// Not `NAME.json`: a server may be called `con`, which no file can be on
/// Windows.
fn path(dir: &Path, name: &str, what: &str) -> PathBuf {
    dir.join(format!("server-{name}.{what}"))
}

/// What is known of the sign-in to `name`, without the tokens and without
/// opening the secret store.
pub fn mark(state_dir: &Path, name: &str) -> Option<Mark> {
    read_mark(&path(&folder(state_dir), name, "json"), name)
}

fn read_mark(path: &Path, name: &str) -> Option<Mark> {
    let text = std::fs::read(path).ok()?;
    let mark: Mark = serde_json::from_slice(&text).ok()?;
    (mark.name == name).then_some(mark)
}

/// What the store has under a name.
enum Read {
    Nothing,
    Whole(SecretString),
    /// Its pieces are not of one time.
    Torn,
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL: &str = "https://mcp.example.com/mcp";

    fn text(s: &str) -> SecretString {
        SecretString::from(s.to_owned())
    }

    fn store(dir: &Path) -> Arc<SecretStore> {
        let file = dir.join("secrets.age");
        let store = SecretStore::with_backend(Backend::File, file.clone()).with_work_factor(2);
        if file.exists() {
            store.unlock(text("pass phrase")).expect("unlock");
        } else {
            store.create(text("pass phrase")).expect("create");
        }
        Arc::new(store)
    }

    /// A sign-in whose tokens have this many characters.
    fn entry(name: &str, long: usize) -> Entry {
        Entry {
            url: URL.into(),
            resource: "https://mcp.example.com".into(),
            endpoints: Endpoints {
                issuer: "https://auth.example.com".into(),
                authorize: "https://auth.example.com/authorize".into(),
                token: "https://auth.example.com/token".into(),
                revoke: None,
                secret_in_body: true,
            },
            client: Client {
                id: "c\u{fc}\u{1f511}".into(),
                secret: Some(text("client-canary")),
                redirect: "http://localhost:1/callback".into(),
                registered: true,
                scopes: vec!["read".into(), "write".into()],
            },
            scopes: vec!["write".into()],
            tokens: Tokens {
                access: text(&name.repeat(long)),
                refresh: Some(text(&format!("r-{}", name.repeat(long)))),
                until: Some(now() + 3600),
            },
        }
    }

    fn access(e: Option<Entry>) -> String {
        let e = e.expect("a sign-in");
        assert_eq!(e.client.id, "c\u{fc}\u{1f511}");
        assert_eq!(
            e.client.secret.expect("a secret").expose_secret(),
            "client-canary"
        );
        assert!(e.endpoints.secret_in_body);
        assert_eq!(e.client.scopes, ["read", "write"]);
        assert_eq!(e.scopes, ["write"]);
        e.tokens.access.expose_secret().to_owned()
    }

    /// Windows keeps no more than 2,560 bytes of UTF-16 under one name.
    #[test]
    fn long_tokens_are_split_and_read_whole() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store(dir.path());
        let all = SignIns::new(dir.path(), Arc::clone(&store)).in_pieces();
        let names = || store.names().expect("names").expect("a file");
        // From long to short and back: nothing of an older one stays.
        for (name, long) in [
            ("a", 3000),
            ("b", 3000),
            ("c", 10),
            ("d", 2000),
            ("e", 5000),
        ] {
            all.keep("tracker", &entry(name, long)).expect("kept");
            let read = all.load("tracker", URL).expect("read");
            assert_eq!(access(read), name.repeat(long));
            let elsewhere = all.load("tracker", "https://other.example.com/mcp");
            assert!(elsewhere.expect("read").is_none());
            let mut whole = 0;
            for n in names() {
                assert!(n == "mcp.tracker" || n.starts_with("mcp.tracker."), "{n}");
                let value = store.get(&n).expect("a value");
                let long = value.expose_secret().encode_utf16().count();
                assert!(long <= 1280, "{n} has {long}");
                whole += long;
            }
            assert!(whole < 2 * long + 1500, "{name}: {whole}");
        }
        assert!(all.forget("tracker").expect("forgotten"));
        assert_eq!(names(), Vec::<String>::new());
    }

    /// A secrets file of another time, which nobody has unlocked, does not keep
    /// what is in the keyring from being forgotten there: all of it.
    #[test]
    fn a_locked_file_does_not_stop_the_keyring_from_forgetting() {
        let dir = tempfile::tempdir().expect("tempdir");
        drop(store(dir.path()));
        let path = dir.path().join("secrets.age");
        let store = Arc::new(crate::secrets::tests::with_a_keyring(path));
        assert!(store.is_locked());
        assert_eq!(store.backend(), Backend::Keyring);
        let all = SignIns::new(dir.path(), Arc::clone(&store)).in_pieces();
        all.keep("tracker", &entry("a", 3000)).expect("kept");
        assert!(store.get("mcp.tracker.a2").is_ok());
        // Nobody who signs out is asked for the passphrase of that file.
        assert!(!store.needs_passphrase(&secret_name("tracker")));
        assert!(all.forget("tracker").expect("forgotten"));
        for gone in ["mcp.tracker", "mcp.tracker.a1", "mcp.tracker.a2"] {
            assert!(
                matches!(store.get(gone), Err(SecretError::Locked)),
                "{gone}"
            );
        }
        assert_eq!(all.mark("tracker"), None);
        // What is not in the keyring can be in the file: that is said.
        assert!(matches!(all.forget("tracker"), Err(SecretError::Locked)));
    }

    /// Who reads while another writes sees the old sign-in or the new one.
    #[test]
    fn a_torn_write_is_read_again() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store(dir.path());
        let all = Arc::new(SignIns::new(dir.path(), Arc::clone(&store)).in_pieces());
        all.keep("tracker", &entry("a", 3000)).expect("kept");
        // The writer has the lock, and one of the pieces is of another time.
        let held = all.hold("tracker").expect("held");
        let old = store.get("mcp.tracker.a2").expect("a piece");
        store.set("mcp.tracker.a2", text("other")).expect("set");
        assert!(matches!(all.read("tracker"), Ok(Read::Torn)));
        let reader = {
            let all = Arc::clone(&all);
            std::thread::spawn(move || access(all.load("tracker", URL).expect("read")))
        };
        // Long enough for one that does not wait to come back with nothing.
        std::thread::sleep(Duration::from_millis(200));
        store.set("mcp.tracker.a2", old).expect("set");
        drop(held);
        assert_eq!(reader.join().expect("read"), "a".repeat(3000));
        // Whoever stopped in the middle of a write had not touched the old.
        store.set("mcp.tracker.b1", text("half")).expect("set");
        let read = all.load("tracker", URL).expect("read");
        assert_eq!(access(read), "a".repeat(3000));
    }

    #[test]
    fn who_is_not_signed_in_is_not_asked_for_a_passphrase() {
        let dir = tempfile::tempdir().expect("tempdir");
        drop(store(dir.path()));
        let file = dir.path().join("secrets.age");
        let locked = Arc::new(SecretStore::with_backend(Backend::File, file));
        assert!(locked.is_locked());
        let all = SignIns::new(dir.path(), locked);
        // The mark tells it without the store.
        assert_eq!(all.mark("tracker"), None);
        assert!(matches!(all.load("tracker", URL), Err(SecretError::Locked)));
        let open = SignIns::new(dir.path(), store(dir.path()));
        open.keep("tracker", &entry("a", 10)).expect("kept");
        let mark = all.mark("tracker").expect("a mark");
        assert_eq!((mark.url.as_str(), mark.renews), (URL, true));
        assert_eq!(mark.host, "auth.example.com");
        assert_eq!(mark.scopes, ["write"]);
        // Another name that is the same file here and there.
        assert_eq!(all.mark("Tracker"), None);
        let text = std::fs::read_to_string(all.path("tracker", "json")).expect("a file");
        assert!(!text.contains("canary") && !text.contains("aaaa"), "{text}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let of = |p| std::fs::metadata(p).expect("there").permissions().mode() & 0o777;
            assert_eq!(of(all.path("tracker", "json")), 0o600);
            assert_eq!(of(all.dir.clone()), 0o700);
        }
    }

    #[test]
    fn a_sign_in_says_nothing_of_itself() {
        let e = entry("a", 100);
        let shown = format!("{e:?}");
        assert!(shown.contains("auth.example.com"), "{shown}");
        assert!(
            !shown.contains("aaaa") && !shown.contains("canary"),
            "{shown}"
        );
        assert!(can_keep("linear-2_x") && !can_keep("a.b") && !can_keep(""));
        assert!(!can_keep(&"a".repeat(41)));
    }
}
