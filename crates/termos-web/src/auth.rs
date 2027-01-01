// SPDX-License-Identifier: GPL-3.0-or-later
//! Who may come in (D-184): one-time codes, the devices that signed in with
//! one, and links to look at one session.
//!
//! - **A code** is good once, for [`CODE_LASTS`], and there is one at a time.
//!   Nobody has more than [`TRIES_EACH`] tries, and after [`TRIES_ALL`] it is
//!   gone.
//! - **A device** has two secrets of 256 bits. One is in a cookie, which no
//!   script can read, but which a browser also takes to the other ports of the
//!   same computer. The other is kept by the page, and only TermOS's own page
//!   can read it. Each is nothing without the other. Only hashes are kept, so
//!   the file with the devices signs nobody in.
//! - **A link** has such a secret too. Links are not written down: they end
//!   with the server.

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::push::Subscription;

/// How long a code can be used.
pub const CODE_LASTS: Duration = Duration::from_mins(5);
/// How many wrong codes one address may send.
const TRIES_EACH: u32 = 10;
/// How many end the right one, whoever sent them.
const TRIES_ALL: u32 = 100;
/// Without letters and digits that look like others.
const LETTERS: &[u8; 30] = b"ABCDEFGHJKMNPQRSTVWXYZ23456789";
const CODE_LEN: usize = 8;
/// More devices than that are a mistake, or an attack.
const MAX_DEVICES: usize = 32;
const MAX_LINKS: usize = 16;
const DAY: u64 = 24 * 60 * 60;

/// What a device may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum Rights {
    /// See the screen.
    Look,
    /// See the screen and the agents, and answer what those ask.
    #[default]
    Answer,
    /// All that the user can do at the computer.
    All,
}

impl Rights {
    pub const EACH: [Rights; 3] = [Rights::Look, Rights::Answer, Rights::All];

    pub fn words(self) -> &'static str {
        match self {
            Rights::Look => "look",
            Rights::Answer => "look and answer agents",
            Rights::All => "everything, typing too",
        }
    }

    pub fn sees_agents(self) -> bool {
        self != Rights::Look
    }
}

/// The hash of a secret, as it is kept and compared. Two of them may be
/// compared like any numbers: how long that takes says nothing of a secret.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Hash([u8; 32]);

impl Hash {
    fn of(secret: &str) -> Self {
        Self(Sha256::digest(secret.as_bytes()).into())
    }
}

/// A secret that was just made: it is shown or sent once.
pub struct Secret(String);

impl Secret {
    fn fresh() -> Result<Self, AuthError> {
        let mut raw = [0u8; 32];
        getrandom::fill(&mut raw).map_err(|_| AuthError::NoRandom)?;
        Ok(Self(URL_SAFE_NO_PAD.encode(raw)))
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(..)")
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum AuthError {
    #[error("this code is not right, or no longer good")]
    WrongCode,
    #[error("too many devices are signed in: sign one out first")]
    TooMany,
    #[error("the system gives no random numbers")]
    NoRandom,
    #[error("the devices cannot be kept: {0}")]
    NotKept(String),
}

/// A device that signed in.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Device {
    pub id: u64,
    /// What its browser says it is.
    pub name: String,
    pub rights: Rights,
    /// Unix seconds.
    pub since: u64,
    pub until: u64,
    /// Of the cookie, and of what its page keeps.
    hash: Hash,
    key: Hash,
    /// Where its notifications go, when it wants them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub push: Option<Subscription>,
}

impl std::fmt::Debug for Device {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Device")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("rights", &self.rights)
            .field("until", &self.until)
            .field("alerts", &self.push.is_some())
            .finish_non_exhaustive()
    }
}

/// A link to look at one session.
#[derive(Debug, Clone)]
pub struct Link {
    pub id: u64,
    pub session: String,
    /// The session itself: another one can get its name.
    pub(crate) id_there: Option<String>,
    pub until: Instant,
    hash: Hash,
}

/// What a device keeps, each in its own place.
#[derive(Debug)]
pub struct Pair {
    pub cookie: Secret,
    pub key: Secret,
}

struct Code {
    hash: Hash,
    rights: Rights,
    until: Instant,
    wrong: HashMap<IpAddr, u32>,
}

/// What is kept of it all.
#[derive(Default, Serialize, Deserialize)]
struct File {
    devices: Vec<Device>,
}

/// Everybody who may come in.
pub struct Doors {
    file: PathBuf,
    devices: Vec<Device>,
    links: Vec<Link>,
    code: Option<Code>,
    next: u64,
}

impl std::fmt::Debug for Doors {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Doors")
            .field("devices", &self.devices)
            .field("links", &self.links.len())
            .field("code", &self.code.is_some())
            .finish_non_exhaustive()
    }
}

pub(crate) fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// A code as somebody types it: in any case, with or without the dash.
fn plain(code: &str) -> String {
    code.chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .map(|c| c.to_ascii_uppercase())
        .take(CODE_LEN + 1)
        .collect()
}

fn fresh_code() -> Result<String, AuthError> {
    let mut code = String::with_capacity(CODE_LEN);
    let n = LETTERS.len() as u8;
    // What does not divide evenly is drawn again, so each letter is as
    // likely as the others.
    let limit = u8::MAX - u8::MAX % n;
    while code.len() < CODE_LEN {
        let mut raw = [0u8; 16];
        getrandom::fill(&mut raw).map_err(|_| AuthError::NoRandom)?;
        let good = raw.iter().filter(|b| **b < limit);
        let letters = good.map(|b| char::from(LETTERS[usize::from(b % n)]));
        code.extend(letters.take(CODE_LEN - code.len()));
    }
    Ok(code)
}

impl Doors {
    /// With the devices that `file` names. What cannot be read signs nobody
    /// in.
    pub fn open(file: PathBuf) -> Self {
        let kept: File = match std::fs::read(&file) {
            Ok(b) => serde_json::from_slice(&b).unwrap_or_else(|e| {
                tracing::warn!("the signed-in devices cannot be read: {e}");
                File::default()
            }),
            Err(_) => File::default(),
        };
        let next = kept.devices.iter().map(|d| d.id).max().unwrap_or(0) + 1;
        let mut doors = Self {
            file,
            devices: kept.devices,
            links: Vec::new(),
            code: None,
            next,
        };
        doors.sweep();
        doors
    }

    /// Takes away what is over.
    fn sweep(&mut self) {
        let (unix, now) = (unix_now(), Instant::now());
        self.devices.retain(|d| d.until > unix);
        self.links.retain(|l| l.until > now);
        self.code.take_if(|c| c.until <= now);
    }

    fn keep(&self) -> Result<(), AuthError> {
        let file = File {
            devices: self.devices.clone(),
        };
        let body = serde_json::to_vec_pretty(&file).unwrap_or_default();
        write_private(&self.file, &body).map_err(|e| AuthError::NotKept(e.to_string()))
    }

    /// A new code for a device with these rights, instead of one that is
    /// open.
    pub fn new_code(&mut self, rights: Rights) -> Result<Secret, AuthError> {
        let code = fresh_code()?;
        self.code = Some(Code {
            hash: Hash::of(&code),
            rights,
            until: Instant::now() + CODE_LASTS,
            wrong: HashMap::new(),
        });
        Ok(Secret(format!("{}-{}", &code[..4], &code[4..])))
    }

    /// Until when the code can be used; `None`: there is none, or it was
    /// used.
    pub fn code_until(&self) -> Option<Instant> {
        let c = self.code.as_ref()?;
        (c.until > Instant::now()).then_some(c.until)
    }

    pub fn forget_code(&mut self) {
        self.code = None;
    }

    /// Signs a device in with the code, for `days`. `from`: who asks.
    pub fn sign_in(
        &mut self,
        code: &str,
        from: IpAddr,
        name: &str,
        days: u16,
    ) -> Result<(Device, Pair), AuthError> {
        self.sweep();
        let open = self.code.as_mut().ok_or(AuthError::WrongCode)?;
        let before = open.wrong.get(&from).copied().unwrap_or(0);
        if before >= TRIES_EACH {
            return Err(AuthError::WrongCode);
        }
        if open.hash != Hash::of(&plain(code)) {
            open.wrong.insert(from, before + 1);
            if open.wrong.values().sum::<u32>() >= TRIES_ALL {
                tracing::warn!("too many wrong codes: the open one is gone");
                self.code = None;
            }
            return Err(AuthError::WrongCode);
        }
        if self.devices.len() >= MAX_DEVICES {
            return Err(AuthError::TooMany);
        }
        let rights = open.rights;
        let pair = Pair {
            cookie: Secret::fresh()?,
            key: Secret::fresh()?,
        };
        // Good once, also when what follows fails.
        self.code = None;
        let since = unix_now();
        let device = Device {
            id: self.next,
            name: name.to_owned(),
            rights,
            since,
            until: since + u64::from(days) * DAY,
            hash: Hash::of(&pair.cookie.0),
            key: Hash::of(&pair.key.0),
            push: None,
        };
        self.next += 1;
        self.devices.push(device.clone());
        if let Err(e) = self.keep() {
            self.devices.pop();
            return Err(e);
        }
        Ok((device, pair))
    }

    /// The device with this cookie: nothing for it yet, without its key.
    pub(crate) fn has_cookie(&self, cookie: &str) -> Option<&Device> {
        let hash = Hash::of(cookie);
        let now = unix_now();
        self.devices
            .iter()
            .find(|d| d.hash == hash && d.until > now)
    }

    /// The device whose secrets these are.
    pub fn device(&self, cookie: &str, key: &str) -> Option<&Device> {
        let key = Hash::of(key);
        self.has_cookie(cookie).filter(|d| d.key == key)
    }

    /// The device with this id, as it is now.
    pub fn by_id(&self, id: u64) -> Option<&Device> {
        let now = unix_now();
        self.devices.iter().find(|d| d.id == id && d.until > now)
    }

    pub fn devices(&self) -> Vec<Device> {
        let now = unix_now();
        let open = self.devices.iter().filter(|d| d.until > now);
        open.cloned().collect()
    }

    pub fn sign_out(&mut self, id: u64) -> Result<(), AuthError> {
        self.devices.retain(|d| d.id != id);
        self.keep()
    }

    pub fn set_rights(&mut self, id: u64, rights: Rights) -> Result<(), AuthError> {
        self.change(id, |d| {
            d.rights = rights;
            if !rights.sees_agents() {
                d.push = None;
            }
        })
    }

    pub fn set_push(&mut self, id: u64, push: Option<Subscription>) -> Result<(), AuthError> {
        self.change(id, |d| d.push = push.filter(|_| d.rights.sees_agents()))
    }

    fn change(&mut self, id: u64, f: impl FnOnce(&mut Device)) -> Result<(), AuthError> {
        if let Some(d) = self.devices.iter_mut().find(|d| d.id == id) {
            f(d);
        }
        self.keep()
    }

    /// A link to look at `session`, for as long as `lasts`, and its number.
    pub fn new_link(&mut self, session: &str, lasts: Duration) -> Result<(u64, Secret), AuthError> {
        self.sweep();
        if self.links.len() >= MAX_LINKS {
            return Err(AuthError::TooMany);
        }
        let secret = Secret::fresh()?;
        self.links.push(Link {
            id: self.next,
            session: session.to_owned(),
            id_there: None,
            until: Instant::now() + lasts,
            hash: Hash::of(&secret.0),
        });
        self.next += 1;
        Ok((self.next - 1, secret))
    }

    /// Which session link `id` is for; `None`: there is no such session.
    pub(crate) fn link_is_for(&mut self, id: u64, session: Option<String>) {
        match session {
            Some(s) => {
                if let Some(l) = self.links.iter_mut().find(|l| l.id == id) {
                    l.id_there = Some(s);
                }
            }
            None => self.end_link(id),
        }
    }

    pub fn link(&self, secret: &str) -> Option<&Link> {
        let hash = Hash::of(secret);
        let now = Instant::now();
        self.links.iter().find(|l| l.hash == hash && l.until > now)
    }

    pub fn link_by_id(&self, id: u64) -> Option<&Link> {
        let now = Instant::now();
        self.links.iter().find(|l| l.id == id && l.until > now)
    }

    pub fn links(&self) -> Vec<Link> {
        let now = Instant::now();
        let open = self.links.iter().filter(|l| l.until > now);
        open.cloned().collect()
    }

    pub fn end_link(&mut self, id: u64) {
        self.links.retain(|l| l.id != id);
    }
}

/// Writes a file that only the user can read, whole or not at all.
pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let dir = path.parent().unwrap_or(Path::new("."));
    let mut make = std::fs::DirBuilder::new();
    make.recursive(true);
    let mut open = std::fs::OpenOptions::new();
    open.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
        make.mode(0o700);
        open.mode(0o600);
    }
    make.create(dir)?;
    let mut raw = [0u8; 8];
    getrandom::fill(&mut raw).map_err(|e| std::io::Error::other(e.to_string()))?;
    let new = dir.join(format!(".new-{:016x}", u64::from_le_bytes(raw)));
    let mut file = open.open(&new)?;
    let written = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    let moved = written.and_then(|()| std::fs::rename(&new, path));
    if moved.is_err() {
        let _ = std::fs::remove_file(&new);
    }
    moved
}

#[cfg(test)]
mod tests {
    use super::*;

    const ME: IpAddr = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);

    fn doors(dir: &Path) -> Doors {
        Doors::open(dir.join("web/test.json"))
    }

    #[test]
    fn a_code_signs_one_device_in() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut d = doors(dir.path());
        assert_eq!(
            d.sign_in("AAAA-AAAA", ME, "x", 30).expect_err("no code"),
            AuthError::WrongCode
        );
        let code = d.new_code(Rights::Look).expect("code");
        assert_eq!(code.expose().len(), 9);
        let typed = code.expose().to_lowercase().replace('-', " ");
        let (device, secret) = d.sign_in(&typed, ME, "Phone", 30).expect("signed in");
        assert_eq!(
            (device.rights, device.name.as_str()),
            (Rights::Look, "Phone")
        );
        assert_eq!(device.until - device.since, 30 * DAY);
        let of = |d: &Doors| {
            let (c, k) = (secret.cookie.expose(), secret.key.expose());
            d.device(c, k).map(|x| x.id)
        };
        assert_eq!(of(&d), Some(device.id));
        // Neither half is enough, nor the two the wrong way round.
        let (c, k) = (secret.cookie.expose(), secret.key.expose());
        for (a, b) in [(c, c), (k, k), (k, c), (c, ""), ("", k)] {
            assert!(d.device(a, b).is_none());
        }
        // Once.
        assert!(d.code_until().is_none());
        assert!(d.sign_in(&typed, ME, "Another", 30).is_err());
        // Another server finds the device, and no secret in the file.
        let kept = std::fs::read_to_string(dir.path().join("web/test.json")).expect("file");
        for s in [c, k] {
            assert!(!kept.contains(s) && !format!("{d:?} {secret:?}").contains(s));
        }
        let mut d = doors(dir.path());
        assert!(of(&d).is_some());
        d.sign_out(device.id).expect("kept");
        assert!(of(&d).is_none());
        assert!(of(&doors(dir.path())).is_none());
    }

    #[test]
    fn who_guesses_has_few_tries() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut d = doors(dir.path());
        let code = d.new_code(Rights::All).expect("code");
        let other = |n: u8| IpAddr::from([192, 168, 1, n]);
        for _ in 0..TRIES_EACH {
            assert!(d.sign_in("2222-2222", other(1), "x", 30).is_err());
        }
        // That one is out, with the right code too; the user is not.
        assert!(d.sign_in(code.expose(), other(1), "x", 30).is_err());
        assert!(d.sign_in(code.expose(), ME, "x", 30).is_ok());
        let code = d.new_code(Rights::All).expect("code");
        for n in 0..TRIES_ALL {
            let _ = d.sign_in("2222-2222", other((n / TRIES_EACH) as u8), "x", 30);
        }
        assert!(d.code_until().is_none());
        assert!(d.sign_in(code.expose(), ME, "x", 30).is_err());
        // Nor is a longer one cut to the right one.
        let code = d.new_code(Rights::All).expect("code");
        let longer = format!("{}A", code.expose());
        assert!(d.sign_in(&longer, ME, "x", 30).is_err());
        assert!(d.sign_in(code.expose(), ME, "x", 30).is_ok());
    }

    #[test]
    fn what_is_over_lets_nobody_in() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut d = doors(dir.path());
        let code = d.new_code(Rights::All).expect("code");
        d.code.as_mut().expect("code").until = Instant::now();
        assert!(d.sign_in(code.expose(), ME, "x", 30).is_err());
        let code = d.new_code(Rights::All).expect("code");
        let (device, secret) = d.sign_in(code.expose(), ME, "x", 1).expect("signed in");
        d.devices[0].until = unix_now();
        assert!(d.has_cookie(secret.cookie.expose()).is_none());
        assert!(d.by_id(device.id).is_none());
        assert!(d.devices().is_empty());
        let (_, link) = d.new_link("main", Duration::ZERO).expect("link");
        assert!(d.link(link.expose()).is_none());
        let (_, link) = d.new_link("main", Duration::from_secs(60)).expect("link");
        let id = d.link(link.expose()).expect("open").id;
        // A link signs no device in, nor the other way round.
        assert!(d.has_cookie(link.expose()).is_none());
        d.end_link(id);
        assert!(d.link(link.expose()).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn only_the_user_reads_the_file() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("web/x.json");
        write_private(&file, b"1").expect("written");
        write_private(&file, b"2").expect("written again");
        assert_eq!(std::fs::read(&file).expect("read"), b"2");
        let mode = |p: &Path| p.metadata().expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode(&file), 0o600);
        assert_eq!(mode(file.parent().expect("dir")), 0o700);
    }
}
