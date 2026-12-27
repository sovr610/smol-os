// SPDX-License-Identifier: GPL-3.0-or-later
//! Asks a forge through the user's own `gh` or `glab`, whose sign-in it is.
//!
//! - They get no terminal and no prompt, start in TermOS's state folder (they
//!   run git where they are), and none of the variables that change what they
//!   print. Their tokens stay with them.
//! - They run in a group of their own, and for two minutes at most: one that
//!   is stopped while it renews its sign-in can lose it, so Ctrl-C here does
//!   not reach it.
//! - What counts is the answer of the forge, not their exit status: GitHub
//!   can answer a part of a question and say that another failed.

use std::cell::Cell;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use secrecy::SecretString;
use serde::Deserialize;
use termos_core::redact::Redactor;

use super::Kind;
use super::look::line;

/// The longest one request may take.
const LIMIT: Duration = Duration::from_secs(120);
/// The largest answer that is read, but for logs.
pub const MOST: usize = 16 * 1024 * 1024;
/// Of what goes wrong only the beginning is of use.
const MOST_SAID: usize = 64 * 1024;

/// Why there is no answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Trouble {
    /// The program is not there.
    Missing,
    SignedOut,
    /// The forge does not allow it, or the program does not know how.
    Refused(String),
    /// Too many requests; from when on it goes again (Unix milliseconds).
    Limited(Option<i64>),
    /// There is none, or this account may not see it.
    Gone,
    Offline(String),
    /// There is one, and it is none that TermOS knows.
    Unread,
}

impl Trouble {
    /// It will not get better by waiting.
    pub fn is_final(&self) -> bool {
        matches!(self, Self::Missing | Self::SignedOut | Self::Gone)
    }

    /// What to tell the user, and what they can do.
    pub fn says(&self, kind: Kind, host: &str) -> String {
        let program = kind.program();
        match self {
            Self::Missing => {
                let page = match kind {
                    Kind::GitHub => "https://cli.github.com",
                    Kind::GitLab => "https://gitlab.com/gitlab-org/cli",
                };
                format!("`{program}` is not installed, and TermOS asks {host} through it ({page})")
            }
            Self::SignedOut => format!(
                "`{program}` is not signed in to {host}: `{program} auth login --hostname {host}`"
            ),
            Self::Refused(why) => format!("{host} refused: {why}"),
            Self::Limited(Some(at)) => format!(
                "the requests to {host} are used up until {}",
                crate::turns_app::when(*at)
            ),
            Self::Limited(None) => format!("too many requests to {host} for now"),
            Self::Gone => "it is not there, or your account may not see it".to_owned(),
            Self::Offline(why) => format!("no answer from {host}: {why}"),
            Self::Unread => format!("{host} gave an answer that TermOS cannot read"),
        }
    }
}

/// A request to a forge.
#[derive(Debug, Clone)]
pub struct Api<'a> {
    pub path: &'a str,
    /// Sent as it is; without one it is a plain question.
    pub body: Option<String>,
}

impl<'a> Api<'a> {
    pub fn get(path: &'a str) -> Self {
        Self { path, body: None }
    }
}

/// An answer that is one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reply {
    pub body: Vec<u8>,
    /// How many pages there are (GitLab).
    pub pages: Option<u32>,
    /// From when on it goes again, where the requests are used up.
    pub reset: Option<i64>,
}

pub type Answer = Result<Reply, Trouble>;

/// Who asks: `gh` or `glab`, or a stand-in in tests.
pub trait Ask {
    fn api(&self, req: &Api<'_>) -> Answer;
    /// Gives the log at `path` to `to`, piece by piece.
    fn log(&self, path: &str, to: &mut dyn FnMut(&[u8])) -> Result<(), Trouble>;
}

/// The first lines of an answer: its status, and what it says of limits.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Head {
    status: u16,
    retry_after: Option<i64>,
    left: Option<u32>,
    reset: Option<i64>,
    pages: Option<u32>,
}

/// Takes the head off an answer that comes in pieces.
#[derive(Debug, Default)]
struct Answered {
    waiting: Vec<u8>,
    /// `None`: it did not come yet. `Some(None)`: this is no answer.
    head: Option<Option<Head>>,
}

impl Answered {
    /// A head longer than this is none.
    const MOST: usize = 128 * 1024;

    /// The part of the answer itself in `bytes`.
    fn feed(&mut self, bytes: &[u8], to: &mut dyn FnMut(&[u8])) {
        if self.head.is_some() {
            to(bytes);
            return;
        }
        self.waiting.extend_from_slice(bytes);
        let start = &self.waiting[..self.waiting.len().min(5)];
        if !b"HTTP/".starts_with(start) {
            self.head = Some(None);
        } else if let Some(end) = end_of_head(&self.waiting) {
            self.head = Some(Some(head(&self.waiting[..end])));
            self.waiting.drain(..end);
        } else if self.waiting.len() > Self::MOST {
            self.head = Some(None);
        } else {
            return;
        }
        to(&std::mem::take(&mut self.waiting));
    }

    fn head(self) -> Option<Head> {
        self.head.flatten()
    }
}

/// Where the empty line after the head ends.
fn end_of_head(bytes: &[u8]) -> Option<usize> {
    let mut at = 0;
    for l in bytes.split_inclusive(|b| *b == b'\n') {
        at += l.len();
        if l == b"\n" || l == b"\r\n" {
            return Some(at);
        }
    }
    None
}

fn head(bytes: &[u8]) -> Head {
    let text = String::from_utf8_lossy(bytes);
    let mut lines = text.lines();
    let status = lines.next().and_then(|l| l.split_whitespace().nth(1));
    let mut h = Head {
        status: status.and_then(|s| s.parse().ok()).unwrap_or(0),
        ..Head::default()
    };
    for l in lines {
        let Some((name, value)) = l.split_once(':') else {
            continue;
        };
        let value = value.trim();
        let number = || value.parse::<i64>().ok();
        match name.trim().to_ascii_lowercase().as_str() {
            "retry-after" => h.retry_after = number(),
            "x-ratelimit-remaining" | "ratelimit-remaining" => h.left = value.parse().ok(),
            "x-ratelimit-reset" | "ratelimit-reset" => h.reset = number(),
            "x-total-pages" => h.pages = value.parse().ok(),
            _ => {}
        }
    }
    h
}

/// The end of a wait: `seconds` as the forge says them can be nonsense.
fn in_reach(at: Option<i64>, now: i64) -> Option<i64> {
    const DAY: i64 = 24 * 60 * 60 * 1000;
    at.filter(|a| (now..now.saturating_add(DAY)).contains(a))
}

/// What an answer means: `said` is what the program wrote about it, `exit`
/// its status, `now` the time.
fn read_answer(
    head: Option<Head>,
    body: Vec<u8>,
    said: &str,
    exit: Option<i32>,
    now: i64,
) -> Answer {
    #[derive(Deserialize)]
    struct Says {
        message: Option<serde_json::Value>,
        error: Option<serde_json::Value>,
    }
    let said = || {
        let first = said.lines().map(str::trim).find(|l| !l.is_empty());
        line(first.unwrap_or("it gave no reason"), 200)
    };
    let Some(head) = head else {
        // It did not get to ask.
        let all = said();
        // gh ends with 4 when it needs a sign-in.
        if exit == Some(4) || all.contains("auth login") {
            return Err(Trouble::SignedOut);
        }
        if all.contains("unknown command") || all.contains("unknown flag") {
            return Err(Trouble::Refused(format!("{all} (is the program too old?)")));
        }
        return Err(Trouble::Offline(all));
    };
    let wait = head
        .retry_after
        .map(|s| now.saturating_add(s.saturating_mul(1000)));
    let reset = head.reset.map(|s| s.saturating_mul(1000));
    let reset = in_reach(wait.or(reset), now);
    if (200..300).contains(&head.status) {
        return Ok(Reply {
            body,
            pages: head.pages,
            reset,
        });
    }
    let why = || {
        let says = serde_json::from_slice::<Says>(&body).ok();
        let text = says.and_then(|s| s.message.or(s.error));
        match text {
            Some(serde_json::Value::String(s)) => line(&s, 200),
            Some(other) => line(&other.to_string(), 200),
            None => said(),
        }
    };
    let limited =
        || head.retry_after.is_some() || head.left == Some(0) || why().contains("rate limit");
    Err(match head.status {
        401 => Trouble::SignedOut,
        429 => Trouble::Limited(reset),
        403 if limited() => Trouble::Limited(reset),
        404 | 410 => Trouble::Gone,
        400..=499 => Trouble::Refused(why()),
        s => Trouble::Offline(format!("{} (HTTP {s})", why())),
    })
}

/// [`read_answer`] of all that a program printed, for the fuzzer.
#[doc(hidden)]
pub fn answer_in(printed: &[u8], said: &str, now: i64) -> Answer {
    let mut answered = Answered::default();
    let mut body = Vec::new();
    answered.feed(printed, &mut |b| body.extend_from_slice(b));
    read_answer(answered.head(), body, said, Some(1), now)
}

/// Variables that make them print something else, ask another forge, or take
/// TermOS for an agent. `CODEX_*` too.
const NOT_THEIRS: &[&str] = &[
    "GH_FORCE_TTY",
    "GH_DEBUG",
    "GH_HOST",
    "GH_REPO",
    "GH_PATH",
    "GLAB_DEBUG_HTTP",
    "DEBUG",
    "CLICOLOR_FORCE",
    "FORCE_COLOR",
    "AI_AGENT",
    "GEMINI_CLI",
    "TERMOS_PANE",
];

/// Quiet, without colour, and without a word to anybody else.
const THEIRS: &[(&str, &str)] = &[
    ("NO_COLOR", "1"),
    ("PAGER", "cat"),
    ("GH_PAGER", "cat"),
    ("GH_PROMPT_DISABLED", "1"),
    ("GH_SPINNER_DISABLED", "1"),
    ("GH_NO_UPDATE_NOTIFIER", "1"),
    ("GH_NO_EXTENSION_UPDATE_NOTIFIER", "1"),
    ("GH_TELEMETRY", "false"),
    ("GLAB_PAGER", "cat"),
    ("GLAB_NO_PROMPT", "1"),
    ("GLAB_CHECK_UPDATE", "false"),
    ("GLAB_SEND_TELEMETRY", "false"),
];

/// Where their tokens can be. They keep them; they are masked in what they
/// print.
const TOKENS: &[&str] = &[
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "GH_ENTERPRISE_TOKEN",
    "GITHUB_ENTERPRISE_TOKEN",
    "GITLAB_TOKEN",
    "GITLAB_ACCESS_TOKEN",
    "OAUTH_TOKEN",
];

/// [`mask`] that also knows what is secret in the project whose main checkout
/// is `main`: a job can print it, too.
pub fn mask_for(main: &Path) -> Redactor {
    let mut mask = mask();
    for (_, value) in crate::leaks::env_values(main) {
        mask.add(&value);
    }
    mask
}

/// A mask that knows the tokens in this environment.
fn mask() -> Redactor {
    let mut mask = Redactor::new();
    for name in TOKENS {
        if let Ok(v) = std::env::var(name) {
            mask.add(&SecretString::from(v));
        }
    }
    mask
}

/// Whether the environment names `host` as the server of `glab`, as a computer
/// without a sign-in does: the token there belongs to it.
fn is_named(host: &str, variable: &dyn Fn(&str) -> Option<String>) -> bool {
    let names = ["GITLAB_HOST", "GITLAB_URI", "GL_HOST"];
    let named = names
        .iter()
        .find_map(|n| variable(n).filter(|v| !v.is_empty()));
    named.is_some_and(|v| {
        let v = v.split_once("://").map_or(v.as_str(), |(_, rest)| rest);
        v.trim_end_matches('/').eq_ignore_ascii_case(host)
    })
}

/// The user's `gh` or `glab`.
#[derive(Debug)]
pub struct Tool {
    kind: Kind,
    host: String,
    program: PathBuf,
    /// Where it starts: no folder an agent writes in.
    dir: PathBuf,
    mask: Redactor,
    limit: Duration,
    /// Older ones do not know the flag for logs with colours.
    colours: Cell<bool>,
}

/// How a run of it ended.
struct Ended {
    exit: Option<i32>,
    /// What it wrote to standard error, masked.
    said: String,
}

enum Piece {
    Out(Vec<u8>),
    Said(Vec<u8>),
    Closed,
}

impl Tool {
    /// The one that can ask `host`. A server of one's own is only asked where
    /// the program is signed in: tokens in its environment go to any host it
    /// is given, and which one that is stands in the repository's settings.
    pub fn find(kind: Kind, host: &str, state_dir: &Path) -> Result<Self, Trouble> {
        let program = termos_core::programs::find(kind.program()).ok_or(Trouble::Missing)?;
        Self::with(program, kind, host, state_dir).checked()
    }

    fn checked(self) -> Result<Self, Trouble> {
        let public = matches!(self.host.as_str(), "github.com" | "gitlab.com")
            || self.host.ends_with(".ghe.com");
        if public || self.is_signed_in() {
            Ok(self)
        } else {
            Err(Trouble::SignedOut)
        }
    }

    /// Whether this server is one the program is signed in to, also when a
    /// sign-in has run out or nobody answers there. Both only look at hosts
    /// they know, and ask no other.
    fn is_signed_in(&self) -> bool {
        if self.kind == Kind::GitLab && is_named(&self.host, &|name| std::env::var(name).ok()) {
            return true;
        }
        let args = ["auth", "status", "--hostname", &self.host];
        let mut c = self.command(&args);
        // Some name their server and its token in the environment.
        if let Some(host) = std::env::var_os("GH_HOST") {
            c.env("GH_HOST", host);
        }
        let ended = self.run(c, None, &mut |_| {});
        // What they say of a host they know has its name as a heading.
        let is_known = |said: &str| said.lines().any(|l| l.trim_end() == self.host);
        ended.is_ok_and(|e| e.exit == Some(0) || is_known(&e.said))
    }

    fn with(program: PathBuf, kind: Kind, host: &str, state_dir: &Path) -> Self {
        Self {
            kind,
            host: host.to_owned(),
            program,
            dir: state_dir.to_owned(),
            mask: mask(),
            limit: LIMIT,
            colours: Cell::new(true),
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(&self.program);
        c.args(args)
            .current_dir(&self.dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for name in NOT_THEIRS {
            c.env_remove(name);
        }
        let codex = std::env::vars_os().filter_map(|(k, _)| k.into_string().ok());
        for name in codex.filter(|k| k.starts_with("CODEX_")) {
            c.env_remove(name);
        }
        for name in termos_core::outer_terminal::inherited() {
            c.env_remove(name);
        }
        c.envs(THEIRS.iter().copied());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt as _;
            c.process_group(0);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            c.creation_flags(windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP);
        }
        c
    }

    /// Runs it to its end; `to` gets its standard output.
    fn run(
        &self,
        mut command: Command,
        input: Option<String>,
        to: &mut dyn FnMut(&[u8]),
    ) -> Result<Ended, Trouble> {
        let offline = |e: std::io::Error| {
            let why = format!("cannot run {}: {e}", self.kind.program());
            Trouble::Offline(line(&why, 200))
        };
        termos_core::paths::ensure_private_dir(&self.dir).map_err(offline)?;
        let mut started = Started::new(&mut command).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => Trouble::Missing,
            _ => offline(e),
        })?;
        let child = &mut started.child;
        if let Some(mut stdin) = child.stdin.take() {
            // On a thread: it may not read all of it before it writes.
            std::thread::spawn(move || {
                let _ = stdin.write_all(input.unwrap_or_default().as_bytes());
            });
        }
        let (tx, rx) = mpsc::sync_channel(16);
        type Pipe = Box<dyn std::io::Read + Send>;
        let out = child.stdout.take().map(|p| (Box::new(p) as Pipe, true));
        let err = child.stderr.take().map(|p| (Box::new(p) as Pipe, false));
        let mut open = 0;
        for (mut pipe, is_out) in out.into_iter().chain(err) {
            open += 1;
            let tx = tx.clone();
            std::thread::spawn(move || {
                let mut buf = vec![0u8; 32 * 1024];
                while let Ok(n @ 1..) = pipe.read(&mut buf) {
                    let bytes = buf[..n].to_vec();
                    let piece = if is_out {
                        Piece::Out(bytes)
                    } else {
                        Piece::Said(bytes)
                    };
                    if tx.send(piece).is_err() {
                        return;
                    }
                }
                let _ = tx.send(Piece::Closed);
            });
        }
        drop(tx);
        let until = Instant::now() + self.limit;
        let mut said = Vec::new();
        while open > 0 {
            match rx.recv_timeout(until.saturating_duration_since(Instant::now())) {
                Ok(Piece::Out(bytes)) => to(&bytes),
                Ok(Piece::Said(bytes)) => {
                    let room = MOST_SAID.saturating_sub(said.len());
                    said.extend_from_slice(&bytes[..bytes.len().min(room)]);
                }
                Ok(Piece::Closed) => open -= 1,
                Err(_) => break,
            }
        }
        let exit = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status.code(),
                Ok(None) if open == 0 && Instant::now() < until => {
                    // Its output has ended, so it is about to.
                    std::thread::sleep(Duration::from_millis(5));
                }
                _ => {
                    started.stop();
                    return Err(Trouble::Offline(format!(
                        "{} took more than {} seconds",
                        self.kind.program(),
                        self.limit.as_secs()
                    )));
                }
            }
        };
        let said = self.mask.text(&String::from_utf8_lossy(&said));
        Ok(Ended { exit, said })
    }

    fn args<'a>(&'a self, path: &'a str, more: &[&'a str]) -> Vec<&'a str> {
        let mut args = vec!["api", "--hostname", &self.host, "--include"];
        args.extend(more);
        args.push(path);
        args
    }

    fn now() -> i64 {
        jiff::Timestamp::now().as_millisecond()
    }
}

/// A program that can be stopped with what it started: `gh` can be a script,
/// or wait for one that keeps its sign-in. On Windows they are in a job.
struct Started {
    child: std::process::Child,
    #[cfg(windows)]
    job: Option<termos_core::job::Job>,
}

impl Started {
    #[cfg(not(windows))]
    fn new(c: &mut Command) -> std::io::Result<Self> {
        Ok(Self { child: c.spawn()? })
    }

    #[cfg(windows)]
    fn new(c: &mut Command) -> std::io::Result<Self> {
        use std::os::windows::io::AsRawHandle as _;
        use std::os::windows::process::CommandExt as _;
        let mut child = c
            .creation_flags(termos_core::job::CREATE_SUSPENDED)
            .spawn()?;
        match termos_core::job::Job::start(child.as_raw_handle(), child.id()) {
            Ok(job) => Ok(Self { child, job }),
            Err(e) => {
                let _ = child.kill();
                Err(e)
            }
        }
    }

    /// Stops it when it takes too long.
    fn stop(&mut self) {
        let child = &mut self.child;
        #[cfg(unix)]
        {
            use rustix::process::{Pid, Signal, kill_process_group};
            let group = i32::try_from(child.id()).ok().and_then(Pid::from_raw);
            if let Some(group) = group {
                let _ = kill_process_group(group, Signal::TERM);
                for _ in 0..40 {
                    if !matches!(child.try_wait(), Ok(None)) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                let _ = kill_process_group(group, Signal::KILL);
            }
        }
        #[cfg(windows)]
        if let Some(job) = &self.job {
            job.terminate();
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

impl Ask for Tool {
    fn api(&self, req: &Api<'_>) -> Answer {
        let more: &[&str] = match req.body {
            // On standard input: `gh.cmd` takes no line breaks in arguments.
            Some(_) => &["--input", "-"],
            None => &[],
        };
        let mut answered = Answered::default();
        let mut body = Vec::new();
        let mut over = false;
        let mut take = |b: &[u8]| {
            over |= body.len() + b.len() > MOST;
            if !over {
                body.extend_from_slice(b);
            }
        };
        let ended = self.run(
            self.command(&self.args(req.path, more)),
            req.body.clone(),
            &mut |b| {
                answered.feed(b, &mut take);
            },
        )?;
        if over {
            return Err(Trouble::Refused("the answer is too large".into()));
        }
        read_answer(answered.head(), body, &ended.said, ended.exit, Self::now())
    }

    fn log(&self, path: &str, to: &mut dyn FnMut(&[u8])) -> Result<(), Trouble> {
        const COLOURS: &str = "--allow-escape-sequences";
        let with = self.kind == Kind::GitHub && self.colours.get();
        let more: &[&str] = if with { &[COLOURS] } else { &[] };
        let mut answered = Answered::default();
        // Of an answer that is an error.
        let mut start = Vec::new();
        let ended = self.run(self.command(&self.args(path, more)), None, &mut |b| {
            answered.feed(b, &mut |b| {
                let room = MOST_SAID.saturating_sub(start.len());
                start.extend_from_slice(&b[..b.len().min(room)]);
                to(b);
            });
        })?;
        if with && ended.said.contains("unknown flag") && ended.said.contains(COLOURS) {
            self.colours.set(false);
            return self.log(path, to);
        }
        let head = answered.head();
        let fine = head
            .as_ref()
            .is_some_and(|h| (200..300).contains(&h.status));
        if fine && ended.exit != Some(0) {
            // An older gh does not print colours, and knows no way to.
            let why = ended.said.lines().next().unwrap_or("it was cut off");
            return Err(Trouble::Refused(line(why, 200)));
        }
        read_answer(head, start, &ended.said, ended.exit, Self::now()).map(drop)
    }
}

/// Which forge `host` is, because `gh` or `glab` is signed in there.
pub fn signed_in(host: &str, state_dir: &Path) -> Option<Kind> {
    [Kind::GitHub, Kind::GitLab].into_iter().find(|kind| {
        let program = termos_core::programs::find(kind.program());
        program.is_some_and(|p| Tool::with(p, *kind, host, state_dir).is_signed_in())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_766_829_600_000;

    fn answer(printed: &str, said: &str) -> Answer {
        answer_in(printed.as_bytes(), said, NOW)
    }

    #[test]
    fn an_answer_is_read_by_its_status() {
        let head = |status: &str, more: &str| format!("HTTP/2.0 {status}\nX: y\r\n{more}\r\n");
        let ok = answer(&(head("200 OK", "X-Total-Pages: 3\r\n") + "{\"a\":1}"), "");
        let ok = ok.expect("fine");
        assert_eq!((ok.body.as_slice(), ok.pages), (&b"{\"a\":1}"[..], Some(3)));
        let of = |status: &str, more: &str, body: &str| {
            answer(&(head(status, more) + body), "gh: x (HTTP 1)").expect_err(status)
        };
        assert_eq!(of("401 Unauthorized", "", "{}"), Trouble::SignedOut);
        assert_eq!(of("404 Not Found", "", "{}"), Trouble::Gone);
        assert_eq!(
            of(
                "403 Forbidden",
                "",
                "{\"message\":\"Resource not accessible\"}"
            ),
            Trouble::Refused("Resource not accessible".into())
        );
        let at = NOW / 1000 + 600;
        let used_up = format!("X-Ratelimit-Remaining: 0\r\nX-Ratelimit-Reset: {at}\r\n");
        assert_eq!(
            of("403 Forbidden", &used_up, "{}"),
            Trouble::Limited(Some(at * 1000))
        );
        assert_eq!(
            of("429 Too Many Requests", "Retry-After: 30\r\n", ""),
            Trouble::Limited(Some(NOW + 30_000))
        );
        // Not until next year.
        assert_eq!(
            of(
                "429 Too Many Requests",
                "Retry-After: 99999999999999999\r\n",
                ""
            ),
            Trouble::Limited(None)
        );
        assert_eq!(
            of(
                "403 Forbidden",
                "",
                "{\"message\":\"secondary rate limit\"}"
            ),
            Trouble::Limited(None)
        );
        assert!(matches!(
            of("502 Bad Gateway", "", "<html>"),
            Trouble::Offline(_)
        ));

        let none = |said: &str| answer("", said).expect_err(said);
        assert_eq!(
            none("To get started with GitHub CLI, please run:  gh auth login"),
            Trouble::SignedOut
        );
        assert_eq!(
            none("error connecting to api.github.com"),
            Trouble::Offline("error connecting to api.github.com".into())
        );
        assert!(matches!(
            none("unknown flag: --hostname"),
            Trouble::Refused(_)
        ));
        assert!(matches!(none(""), Trouble::Offline(_)));
        for t in [
            Trouble::Missing,
            Trouble::SignedOut,
            Trouble::Limited(None),
            Trouble::Limited(Some(NOW)),
            Trouble::Gone,
        ] {
            let says = t.says(Kind::GitHub, "github.com");
            assert!(!says.contains('\n') && !says.is_empty());
        }
    }

    /// The head can be cut anywhere, and what only looks like one is not.
    #[test]
    fn the_head_is_taken_off_however_it_is_cut() {
        let printed = "HTTP/1.1 200 OK\nA: b\r\n\r\nHTTP/1.1 is\n\nthe body";
        for size in 1..printed.len() {
            let mut a = Answered::default();
            let mut body = Vec::new();
            for piece in printed.as_bytes().chunks(size) {
                a.feed(piece, &mut |b| body.extend_from_slice(b));
            }
            assert_eq!(a.head().map(|h| h.status), Some(200));
            assert_eq!(body, b"HTTP/1.1 is\n\nthe body", "in pieces of {size}");
        }
        let mut a = Answered::default();
        a.feed(b"no head", &mut |b| assert_eq!(b, b"no head"));
        assert_eq!(a.head(), None);
    }

    /// Its token is sent there and nowhere else, as `glab` itself does it.
    #[test]
    fn a_server_that_the_environment_names_is_known() {
        let named = |value: &str| {
            let value = value.to_owned();
            is_named("lab.example.com", &move |name| {
                (name == "GITLAB_HOST").then(|| value.clone())
            })
        };
        for yes in ["lab.example.com", "https://Lab.example.com/"] {
            assert!(named(yes), "{yes}");
        }
        for no in ["", "example.com", "lab.example.com.evil.example"] {
            assert!(!named(no), "{no}");
        }
    }

    #[cfg(unix)]
    mod unix {
        use super::*;

        /// A stand-in for `gh`.
        fn tool(dir: &Path, script: &str) -> Tool {
            use std::os::unix::fs::PermissionsExt as _;
            let program = dir.join("gh");
            // Written by a program of its own: another test that starts one
            // just now would hold it open ("text file busy").
            let made = Command::new("sh")
                .args(["-c", "cat > \"$1\" && chmod 700 \"$1\"", "sh"])
                .arg(&program)
                .stdin(Stdio::piped())
                .spawn()
                .and_then(|mut c| {
                    let mut stdin = c.stdin.take().expect("piped");
                    stdin.write_all(format!("#!/bin/sh\n{script}\n").as_bytes())?;
                    drop(stdin);
                    c.wait()
                });
            assert!(made.expect("sh").success());
            let mode = std::fs::metadata(&program)
                .expect("there")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o700);
            Tool::with(program, Kind::GitHub, "github.com", &dir.join("state"))
        }

        #[test]
        fn gh_gets_no_prompt_and_keeps_its_token() {
            let dir = tempfile::tempdir().expect("tempdir");
            let t = tool(
                dir.path(),
                "printf 'HTTP/2.0 200 OK\\n\\r\\n'; pwd; echo \"$*\"; cat; echo; env",
            );
            let mut c = t.command(&["x"]);
            c.env("GH_TOKEN", "x");
            let kept: Vec<_> = c
                .get_envs()
                .map(|(k, v)| (k.to_owned(), v.is_some()))
                .collect();
            for gone in ["GH_REPO", "GH_HOST", "GH_FORCE_TTY", "GH_DEBUG", "AI_AGENT"] {
                assert!(kept.contains(&(gone.into(), false)), "{gone}");
            }
            assert!(TOKENS.iter().all(|t| !NOT_THEIRS.contains(t)));
            let body = "{\"query\": \"a\nb\"}";
            let reply = t
                .api(&Api {
                    path: "graphql",
                    body: Some(body.into()),
                })
                .expect("fine");
            let text = String::from_utf8(reply.body).expect("text");
            let mut lines = text.lines();
            let pwd = lines.next().expect("its folder");
            assert!(pwd.ends_with("/state"), "{pwd}");
            assert_eq!(
                lines.next(),
                Some("api --hostname github.com --include --input - graphql")
            );
            assert!(text.contains(body), "what is asked comes on standard input");
            for set in ["GH_PROMPT_DISABLED=1", "NO_COLOR=1", "GH_PAGER=cat"] {
                assert!(text.contains(set), "{set}");
            }
        }

        #[test]
        fn a_secret_in_an_error_is_masked() {
            let dir = tempfile::tempdir().expect("tempdir");
            let key = format!("ghp_{}", "a1B2".repeat(9));
            let own = "a-token-of-no-known-form";
            let mut t = tool(
                dir.path(),
                &format!("echo 'cannot reach it with {key} {own}' >&2; exit 1"),
            );
            // As one from the environment.
            t.mask.add(&SecretString::from(own.to_owned()));
            let e = t.api(&Api::get("user")).expect_err("no answer");
            assert_eq!(
                e,
                Trouble::Offline("cannot reach it with [redacted] [redacted]".into())
            );
        }

        #[test]
        fn the_flag_an_old_gh_lacks_is_left_out() {
            let dir = tempfile::tempdir().expect("tempdir");
            let calls = dir.path().join("calls");
            let t = tool(
                dir.path(),
                &format!(
                    "echo \"$*\" >> '{}'\ncase \"$*\" in *--allow-escape*) echo 'unknown flag: --allow-escape-sequences' >&2; exit 1;; esac\nprintf 'HTTP/2.0 200 OK\\n\\r\\nthe log'",
                    calls.display()
                ),
            );
            for _ in 0..2 {
                let mut log = Vec::new();
                t.log("repos/o/r/actions/jobs/1/logs", &mut |b| {
                    log.extend_from_slice(b)
                })
                .expect("read");
                assert_eq!(log, b"the log");
            }
            let calls = std::fs::read_to_string(calls).expect("calls");
            assert_eq!(
                calls.lines().count(),
                3,
                "it is asked with it once: {calls}"
            );
        }

        /// Whoever writes a remote's address would else be sent the tokens
        /// in the environment.
        #[test]
        fn a_server_of_ones_own_is_asked_only_where_signed_in() {
            let dir = tempfile::tempdir().expect("tempdir");
            let calls = dir.path().join("calls");
            let script = |exit: u8| format!("echo \"$*\" >> '{}'; exit {exit}", calls.display());
            let of = |host: &str, exit: u8| {
                let mut t = tool(dir.path(), &script(exit));
                t.host = host.into();
                t.checked().map(drop)
            };
            assert_eq!(of("github.example.com", 1), Err(Trouble::SignedOut));
            assert_eq!(of("github.example.com", 0), Ok(()));
            let asked = std::fs::read_to_string(&calls).expect("calls");
            assert_eq!(
                asked,
                "auth status --hostname github.example.com\n".repeat(2)
            );
            for public in ["github.com", "acme.ghe.com"] {
                assert_eq!(of(public, 1), Ok(()));
            }
            assert_eq!(std::fs::read_to_string(&calls).expect("calls"), asked);
        }

        /// The question is whose server it is, not whether all is well there:
        /// both end with 1 when one of several accounts has run out, or when
        /// the server does not answer.
        #[test]
        fn a_server_that_is_known_and_does_not_answer_is_still_known() {
            let dir = tempfile::tempdir().expect("tempdir");
            let of = |said: &str| {
                let mut t = tool(dir.path(), &format!("printf '{said}' >&2; exit 1"));
                t.host = "code.example.com".into();
                t.checked().map(drop)
            };
            for known in [
                "code.example.com\\n  X Timeout trying to log in to code.example.com account me (keyring)\\n",
                "code.example.com\\n  x code.example.com: API call failed: 502\\n\\n  could not authenticate\\n",
            ] {
                assert_eq!(of(known), Ok(()), "{known}");
            }
            for unknown in [
                "You are not logged into any accounts on code.example.com\\n",
                "x code.example.com has not been authenticated with glab; run glab auth login\\n",
                "unknown flag: --hostname\\n",
                "",
            ] {
                assert_eq!(of(unknown), Err(Trouble::SignedOut), "{unknown}");
            }
        }

        /// It ends with what it started, and the wait has an end.
        #[test]
        fn one_that_hangs_is_stopped() {
            let dir = tempfile::tempdir().expect("tempdir");
            let mut t = tool(dir.path(), "sleep 600 & echo $! > pid; wait");
            t.limit = Duration::from_millis(1500);
            let e = t.api(&Api::get("user")).expect_err("no answer");
            assert!(matches!(e, Trouble::Offline(why) if why.contains("took more than")));
            let pid = std::fs::read_to_string(dir.path().join("state/pid")).expect("it ran");
            let gone = || {
                let mut alive = Command::new("kill");
                alive.args(["-0", pid.trim()]).stderr(Stdio::null());
                !alive.status().is_ok_and(|s| s.success())
            };
            let until = Instant::now() + Duration::from_secs(20);
            while !gone() {
                assert!(Instant::now() < until, "what it started runs on");
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
}
