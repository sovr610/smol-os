// SPDX-License-Identifier: GPL-3.0-or-later
//! The conversations the agent CLIs kept, by title and folder (D-139): what
//! the agents were asked to do on a day, from the CLIs' own logs.
//!
//! The logs are read when asked, and nothing is stored, logged or cached:
//! a [`Talk`] has a title of one line, with credentials masked, and its
//! Debug output leaves that out (D-017).
//!
//! - Claude Code: `<account>/projects/<folder>/<uuid>.jsonl`, a row per
//!   message. The title is the name the user gave it (`custom-title`, or
//!   `<uuid>/custom-title.json`), else the one it made (`ai-title`), else
//!   the first prompt, the last one, or a summary. A conversation that went
//!   on in another file (`continued-in`) is one with it.
//! - Codex CLI: `<account>/sessions/YYYY/MM/DD/rollout-….jsonl` (the day it
//!   began) and `archived_sessions/`. Names are in `session_index.jsonl`;
//!   without one, the first message is the title. Two forms are in use:
//!   `user_message`, and `item_completed` with a `UserMessage`.
//! - Gemini CLI: `<.gemini>/tmp/<project>/chats/session-….jsonl` (older
//!   ones `.json`, one object). The title is the summary it writes for an
//!   earlier session, else the first message.
//!
//! What the CLI added itself (tool results, commands' output, reminders)
//! is no prompt, and sub-agents are no conversations of their own.
//!
//! These are the CLIs' own files, not interfaces, as Claude Code 2.1.358,
//! Codex CLI 0.180.0 and Gemini CLI 0.74.1 write them: a line this reader
//! does not understand is skipped. The list can miss some: the CLIs delete
//! old logs (Claude Code and Gemini CLI after 30 days) and keep none for a
//! session told not to.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::fs::File;
use std::io::{self, BufReader, Read as _};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::Deserialize;
use serde_json::Value;
use termos_core::redact::Redactor;

use crate::accounts::{Account, Accounts, DEFAULT, Meta};
use crate::cli_agents::Tool;
use crate::conversations::{
    LONGEST_LINE, TAIL, codex_own, codex_thread, each_line, gemini_projects,
};

/// The longest title.
const TITLE: usize = 100;
/// A quarter of an hour.
const SLOT: i64 = 900;
const DAY: i64 = 86_400;
/// 2020: every one of the CLIs is younger, so an earlier time is wrong.
const OLDEST: i64 = 1_577_836_800;

/// Where an account's CLI keeps its files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Home {
    pub tool: Tool,
    pub account: String,
    pub dir: PathBuf,
}

/// A conversation.
#[derive(Clone, PartialEq, Eq)]
pub struct Talk {
    pub tool: Tool,
    /// The accounts that have it (TermOS copies one to continue it under
    /// another), the one it went on in last first.
    pub accounts: Vec<String>,
    pub id: String,
    /// One line, credentials masked; empty when nothing says what it was
    /// about.
    pub title: String,
    /// Where it was held, as the log says.
    pub folder: Option<PathBuf>,
    /// The times (Unix seconds) of its first and last record.
    pub first: i64,
    pub last: i64,
    /// The quarter hours (Unix time / 900) of the range that have records,
    /// for the caller to sort into the user's days.
    pub active: BTreeSet<i64>,
    /// Not talked to by a person: `claude -p` and the agent SDKs, `codex
    /// exec`, also one that a person went on with (Codex keeps no word of
    /// it). Gemini CLI does not say.
    pub automatic: bool,
    /// The part of `active` in each older copy or part, with its account.
    older: Vec<(String, BTreeSet<i64>)>,
}

impl fmt::Debug for Talk {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Talk")
            .field("tool", &self.tool)
            .field("accounts", &self.accounts)
            .field("id", &self.id)
            .field("folder", &self.folder)
            .field("first", &self.first)
            .field("last", &self.last)
            .field("active", &self.active)
            .field("automatic", &self.automatic)
            .finish_non_exhaustive()
    }
}

impl Talk {
    /// Adds an older part of the same conversation, or an older copy.
    fn add(&mut self, older: Talk) {
        if let Some(a) = older.accounts.first() {
            self.older.push((a.clone(), older.active.clone()));
        }
        self.older.extend(older.older);
        for a in older.accounts {
            if !self.accounts.contains(&a) {
                self.accounts.push(a);
            }
        }
        if self.title.is_empty() {
            self.title = older.title;
        }
        self.folder = self.folder.take().or(older.folder);
        self.first = self.first.min(older.first);
        self.last = self.last.max(older.last);
        self.active.extend(older.active);
    }

    /// The account it was held under in a quarter hour of `active`: a copy
    /// has what came before it too, so the oldest that has it.
    pub fn account_at(&self, slot: i64) -> Option<&str> {
        let held = self.older.iter().rev().find(|(_, a)| a.contains(&slot));
        held.map(|(a, _)| a.as_str())
            .or_else(|| self.accounts.first().map(String::as_str))
    }
}

/// What [`list`] found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Found {
    /// The one with the newest record first.
    pub talks: Vec<Talk>,
    /// Conversations that could not be read: too large, compressed, broken,
    /// or not allowed.
    pub skipped: usize,
}

/// The folders of every account of every CLI, those that exist: `default`
/// as the CLI finds it (Claude Code's also under `~/.config/claude`), then
/// the others.
pub fn homes(
    all: Option<&Accounts>,
    get: &dyn Fn(&str) -> Option<String>,
    home: Option<&Path>,
) -> Vec<Home> {
    let mut out: Vec<Home> = Vec::new();
    for tool in Tool::ALL {
        let accounts = match all {
            Some(a) => a.list(tool),
            None => vec![Account {
                tool,
                name: DEFAULT.to_owned(),
                meta: Meta::default(),
                dir: None,
            }],
        };
        let named: Vec<PathBuf> = accounts
            .iter()
            .filter(|a| !a.is_default())
            .filter_map(|a| a.home(get, home))
            .collect();
        // In a window of another account the CLI's variable names that one's
        // folder: `default` is then where it is without.
        let without = |k: &str| (k != Account::variable(tool)).then(|| get(k)).flatten();
        let moved = get(Account::variable(tool)).is_some_and(|v| !v.is_empty())
            && !accounts
                .iter()
                .filter(|a| a.is_default())
                .filter_map(|a| a.home(get, home))
                .any(|d| named.iter().any(|n| same_folder(n, &d)));
        for a in accounts {
            let dir = if a.is_default() && !moved {
                a.home(&without, home)
            } else {
                a.home(get, home)
            };
            let Some(dir) = dir else {
                continue;
            };
            let second = match tool {
                Tool::Claude if a.is_default() && !moved => {
                    home.map(|h| h.join(".config").join("claude"))
                }
                // In its macOS sandbox it writes there.
                Tool::Gemini if cfg!(target_os = "macos") => {
                    dir.parent().map(|h| h.join(".cache").join(".gemini"))
                }
                _ => None,
            };
            for dir in std::iter::once(dir).chain(second).filter(|d| d.is_dir()) {
                // One of them can be a link to another, or have its logs there.
                let logs = |d: &Path| match tool {
                    Tool::Claude => top(d, "projects"),
                    Tool::Gemini => top(d, "tmp"),
                    // Its archive is a folder of its own.
                    Tool::Codex => d.to_owned(),
                };
                let same = |d: &Path| same_folder(d, &dir) || logs(d) == logs(&dir);
                if !out.iter().any(|h| h.tool == tool && same(&h.dir)) {
                    out.push(Home {
                        tool,
                        account: a.name.clone(),
                        dir,
                    });
                }
            }
        }
    }
    out
}

fn same_folder(a: &Path, b: &Path) -> bool {
    a == b || std::fs::canonicalize(a).is_ok_and(|a| std::fs::canonicalize(b).is_ok_and(|b| a == b))
}

/// The conversations in `homes` with a record from `since` to before
/// `until` (Unix seconds), the one with the newest record first. Files not
/// changed since `since` are not opened. Reading takes a moment: not for
/// the thread that draws.
pub fn list(homes: &[Home], since: i64, until: i64) -> Found {
    list_within(homes, Range::new(since, until), &CAPS)
}

fn list_within(homes: &[Home], range: Range, caps: &Caps) -> Found {
    let mut reader = Reader {
        range,
        caps,
        seen: Vec::new(),
        skipped: 0,
    };
    for home in homes {
        match home.tool {
            Tool::Claude => reader.claude(home),
            Tool::Codex => reader.codex(home),
            Tool::Gemini => reader.gemini(home),
        }
    }
    let mut talks = joined(reader.seen);
    talks.retain(|t| !t.active.is_empty());
    talks.sort_by(|a, b| b.last.cmp(&a.last).then_with(|| a.id.cmp(&b.id)));
    Found {
        talks,
        skipped: reader.skipped,
    }
}

/// How much is read.
struct Caps {
    /// The longest line; a longer one is passed over.
    line: usize,
    /// The largest file read line by line.
    file: u64,
    /// The largest file that is one object (Gemini CLI's old form).
    whole: u64,
}

const CAPS: Caps = Caps {
    line: LONGEST_LINE,
    file: 256 * 1024 * 1024,
    whole: 64 * 1024 * 1024,
};

/// What was asked for.
#[derive(Clone, Copy)]
struct Range {
    since: i64,
    until: i64,
    /// A later time is wrong.
    newest: i64,
}

impl Range {
    fn new(since: i64, until: i64) -> Self {
        Self {
            since,
            until,
            newest: until.max(termos_core::journal::now()).saturating_add(DAY),
        }
    }
}

/// The times of a conversation's records, which are not in order.
struct Times {
    range: Range,
    /// The earliest and the latest.
    ends: Option<(i64, i64)>,
    active: BTreeSet<i64>,
}

impl Times {
    fn new(range: Range) -> Self {
        Self {
            range,
            ends: None,
            active: BTreeSet::new(),
        }
    }

    fn add(&mut self, stamp: &Value) {
        if let Some(t) = seconds(stamp) {
            self.at(t);
        }
    }

    fn at(&mut self, t: i64) {
        if !(OLDEST..=self.range.newest).contains(&t) {
            return;
        }
        self.ends = Some(
            self.ends
                .map_or((t, t), |(first, last)| (first.min(t), last.max(t))),
        );
        if (self.range.since..self.range.until).contains(&t) {
            self.active.insert(t / SLOT);
        }
    }
}

/// A record's time.
fn seconds(stamp: &Value) -> Option<i64> {
    let t: jiff::Timestamp = text(stamp)?.parse().ok()?;
    Some(t.as_second())
}

/// A conversation as one file has it.
struct Seen {
    talk: Talk,
    /// Claude Code: it went on in the conversation with this id.
    next: Option<String>,
}

/// Copies made one, and conversations that went on under another id joined
/// with what came after.
fn joined(mut seen: Vec<Seen>) -> Vec<Talk> {
    seen.sort_by_key(|s| std::cmp::Reverse(s.talk.last));
    let mut all: BTreeMap<(Tool, String), Seen> = BTreeMap::new();
    for s in seen {
        match all.entry((s.talk.tool, s.talk.id.clone())) {
            Entry::Vacant(e) => {
                e.insert(s);
            }
            Entry::Occupied(mut e) => e.get_mut().talk.add(s.talk),
        }
    }
    let after = |key: &(Tool, String)| {
        let next = all.get(key)?.next.clone()?;
        Some((key.0, next)).filter(|k| all.contains_key(k))
    };
    let moves: Vec<_> = all
        .keys()
        .filter_map(|from| {
            let mut to = after(from)?;
            let mut passed = BTreeSet::from([from.clone()]);
            while let Some(next) = after(&to) {
                if !passed.insert(to) {
                    return None; // round in a circle
                }
                to = next;
            }
            Some((from.clone(), to))
        })
        .collect();
    for (from, to) in moves {
        if let Some(older) = all.remove(&from)
            && let Some(newer) = all.get_mut(&to)
        {
            newer.talk.add(older.talk);
        }
    }
    all.into_values().map(|s| s.talk).collect()
}

/// Reads the accounts' logs.
struct Reader<'a> {
    range: Range,
    caps: &'a Caps,
    seen: Vec<Seen>,
    skipped: usize,
}

impl Reader<'_> {
    /// Opens a log changed since the start of the range; its size too. One
    /// that cannot be read is counted.
    fn open(&mut self, log: &Path, largest: u64) -> Option<(File, u64)> {
        let size = self.changed(log)?;
        if size > largest {
            self.skipped += 1;
            return None;
        }
        match File::open(log) {
            Ok(f) => Some((f, size)),
            Err(e) => {
                self.skipped += usize::from(e.kind() != io::ErrorKind::NotFound);
                None
            }
        }
    }

    /// The size of a file changed since the start of the range.
    fn changed(&self, file: &Path) -> Option<u64> {
        let meta = std::fs::symlink_metadata(file).ok()?;
        let changed = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .and_then(|d| i64::try_from(d.as_secs()).ok())
            .is_none_or(|t| t >= self.range.since);
        (meta.is_file() && changed).then_some(meta.len())
    }

    /// Gives `each` every line of a log, and how much of the file comes
    /// after it; whether all went well.
    fn lines(&mut self, log: &Path, each: &mut dyn FnMut(&str, u64)) -> bool {
        let Some((file, size)) = self.open(log, self.caps.file) else {
            return false;
        };
        let read = each_line(file.take(size), self.caps.line, &mut |line, read| {
            each(line, size.saturating_sub(read));
            true
        });
        self.skipped += usize::from(read.is_err());
        read.is_ok()
    }

    /// Reads a Gemini CLI log that is one object.
    fn whole(&mut self, path: &Path, log: &mut GeminiLog) -> bool {
        let Some((file, size)) = self.open(path, self.caps.whole) else {
            return false;
        };
        let read = serde_json::from_reader(BufReader::new(file.take(size)));
        self.skipped += usize::from(read.is_err());
        read.map(|record| log.record(record)).is_ok()
    }

    fn claude(&mut self, home: &Home) {
        for project in entries(&top(&home.dir, "projects")).folders {
            for path in entries(&project).files {
                let Some(id) = claude_id(&path).map(str::to_owned) else {
                    continue;
                };
                let mut log = ClaudeLog::new(self.range);
                if !self.lines(&path, &mut |line, after| log.line(line, after)) {
                    continue;
                }
                let beside = small_file(&project.join(&id).join("custom-title.json"));
                self.seen.extend(log.finish(home, &id, beside.as_deref()));
            }
        }
    }

    fn codex(&mut self, home: &Home) {
        let mut files = Vec::new();
        for dir in ["sessions", "archived_sessions"] {
            under(&top(&home.dir, dir), 3, &mut files);
        }
        let mut names = None;
        for path in files {
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if let Some(name) = name.strip_suffix(".zst") {
                let kept = codex_thread(name).is_some() && self.changed(&path).is_some();
                self.skipped += usize::from(kept);
                continue;
            }
            let Some(id) = codex_thread(name) else {
                continue;
            };
            let mut log = CodexLog::new(self.range);
            if !self.lines(&path, &mut |line, _| log.line(line)) {
                continue;
            }
            let names = names.get_or_insert_with(|| codex_names(&home.dir));
            self.seen.extend(log.finish(home, id, names));
        }
    }

    fn gemini(&mut self, home: &Home) {
        let mut registry = None;
        for project in entries(&top(&home.dir, "tmp")).folders {
            for path in entries(&project.join("chats")).files {
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                let mut log = GeminiLog::new(self.range);
                let read = if !name.starts_with("session-") {
                    false
                } else if name.ends_with(".jsonl") {
                    self.lines(&path, &mut |line, _| log.line(line))
                } else {
                    name.ends_with(".json") && self.whole(&path, &mut log)
                };
                if !read {
                    continue;
                }
                let folder = small_file(&project.join(".project_root")).or_else(|| {
                    let slug = project.file_name()?.to_str()?;
                    registry
                        .get_or_insert_with(|| gemini_projects(&home.dir))
                        .iter()
                        .find(|(_, s)| s.as_str() == Some(slug))
                        .map(|(folder, _)| folder.clone())
                });
                self.seen.extend(log.finish(home, folder.as_deref()));
            }
        }
    }
}

/// What is in a folder.
#[derive(Default)]
struct Entries {
    folders: Vec<PathBuf>,
    files: Vec<PathBuf>,
}

/// The folder with an account's logs. It may be a link: people keep large
/// ones on another disk.
fn top(home: &Path, name: &str) -> PathBuf {
    let dir = home.join(name);
    std::fs::canonicalize(&dir).unwrap_or(dir)
}

/// The folders and regular files in `dir`. Links are not followed, also not
/// `dir` itself: they could lead out of the account's folder.
fn entries(dir: &Path) -> Entries {
    let mut out = Entries::default();
    if !std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
        return out;
    }
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        match e.file_type() {
            Ok(t) if t.is_dir() => out.folders.push(e.path()),
            Ok(t) if t.is_file() => out.files.push(e.path()),
            _ => {}
        }
    }
    out
}

/// The files in `dir` and its folders, `depth` of them down.
fn under(dir: &Path, depth: u32, out: &mut Vec<PathBuf>) {
    let mut here = entries(dir);
    out.append(&mut here.files);
    if depth > 0 {
        for d in here.folders {
            under(&d, depth - 1, out);
        }
    }
}

/// What a small file beside a log says.
fn small_file(path: &Path) -> Option<String> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > 64 * 1024 {
        return None;
    }
    let text = std::fs::read_to_string(path).ok()?;
    Some(text.trim().to_owned()).filter(|t| !t.is_empty())
}

/// A field's text, if that is what is there and there is some: the same
/// field can hold something else in another kind of row.
fn text(field: &Value) -> Option<&str> {
    field.as_str().filter(|t| !t.trim().is_empty())
}

fn is(field: &Value, one_of: &[&str]) -> bool {
    text(field).is_some_and(|t| one_of.contains(&t))
}

fn yes(field: &Value) -> bool {
    field == &Value::Bool(true)
}

/// What a list shows for `text`: one line of at most 100 characters, with
/// credentials masked and nothing in it that a terminal acts on or that
/// hides a part.
pub fn title(text: &str) -> String {
    // Enough that a credential the cut goes through is still known as one.
    const LOOKED_AT: usize = 1000;
    let unseen = |c: char| {
        c.is_control()
            || matches!(c,
                // Writing directions, and characters without a width.
                '\u{ad}' | '\u{34f}' | '\u{61c}' | '\u{115f}' | '\u{1160}' | '\u{17b4}'
                | '\u{17b5}' | '\u{180b}'..='\u{180f}' | '\u{200b}'..='\u{200f}'
                | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{3164}'
                | '\u{fe00}'..='\u{fe0f}' | '\u{feff}' | '\u{ffa0}' | '\u{fff0}'..='\u{fffb}'
                | '\u{1bca0}'..='\u{1bca3}' | '\u{1d173}'..='\u{1d17a}'
                | '\u{e0000}'..='\u{e0fff}')
    };
    let mut line = String::new();
    let mut length = 0;
    for c in text.chars() {
        let c = if c.is_whitespace() { ' ' } else { c };
        if unseen(c) || (c == ' ' && (line.is_empty() || line.ends_with(' '))) {
            continue;
        }
        line.push(c);
        length += 1;
        if length == LOOKED_AT {
            break;
        }
    }
    // Rather too much than too little: a title is worth less than a password.
    let line = Redactor::new().text(line.trim_end());
    match line.char_indices().nth(TITLE) {
        None => line,
        Some(_) => {
            let cut: String = line.chars().take(TITLE - 1).collect();
            format!("{}…", cut.trim_end())
        }
    }
}

/// The first of `texts` that makes a title.
fn first_title<'a>(texts: impl IntoIterator<Item = Option<&'a str>>) -> String {
    texts
        .into_iter()
        .flatten()
        .map(title)
        .find(|t| !t.is_empty())
        .unwrap_or_default()
}

/// Whether an id from a log can be one: it goes into commands that
/// continue the conversation.
fn is_id(id: &str) -> bool {
    id.len() <= 128
        && id.starts_with(|c: char| c.is_ascii_alphanumeric())
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Fills in what is not known yet.
fn keep_first(known: &mut Option<String>, field: &Value) {
    if known.is_none() {
        *known = text(field).map(str::to_owned);
    }
}

fn keep_last(known: &mut Option<String>, field: &Value) {
    if let Some(t) = text(field) {
        *known = Some(t.to_owned());
    }
}

/// `text` between `open` and `close`, the first time.
fn between<'a>(text: &'a str, open: &str, close: &str) -> Option<&'a str> {
    let (_, rest) = text.split_once(open)?;
    rest.split_once(close).map(|(inside, _)| inside.trim())
}

/// The conversation's id in the path of a Claude Code log: a UUID and
/// nothing else, so no copy set aside (`<uuid>.orphaned-….jsonl`) and no
/// sub-agent (`agent-….jsonl`).
fn claude_id(log: &Path) -> Option<&str> {
    let id = log.file_name()?.to_str()?.strip_suffix(".jsonl")?;
    is_uuid(id).then_some(id)
}

fn is_uuid(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

/// A row of a Claude Code log, without its message.
#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct ClaudeRow {
    #[serde(rename = "type")]
    kind: Value,
    timestamp: Value,
    cwd: Value,
    entrypoint: Value,
    session_kind: Value,
    nested_session: Value,
    is_sidechain: Value,
    forked_from: Value,
    custom_title: Value,
    ai_title: Value,
    last_prompt: Value,
    summary: Value,
    relocated_cwd: Value,
    continued_in_session_id: Value,
}

/// What the user asked in a row.
#[derive(Debug, PartialEq, Eq)]
enum Asked {
    Words(String),
    /// A slash command, by its name.
    Command(String),
}

/// What a Claude Code log says.
struct ClaudeLog {
    times: Times,
    /// Somebody said something, not only a sub-agent.
    spoken: bool,
    /// The name the user gave it (`None`: taken back), and whether that is
    /// in the end of the file.
    name: (Option<String>, bool),
    made: Option<String>,
    prompt: Option<String>,
    command: Option<String>,
    last_prompt: Option<String>,
    summary: Option<String>,
    cwd: Option<String>,
    moved: Option<String>,
    /// Whether some rows are from a program that asked, and some from a
    /// person's session: one begun by a script can be taken over.
    program: bool,
    person: bool,
    /// Whether the first and the newest message were in a session of
    /// another one.
    nested: Option<(bool, bool)>,
    /// Started in the background by Claude Code itself.
    daemon: bool,
    next: Option<String>,
}

impl ClaudeLog {
    fn new(range: Range) -> Self {
        Self {
            times: Times::new(range),
            spoken: false,
            name: (None, false),
            made: None,
            prompt: None,
            command: None,
            last_prompt: None,
            summary: None,
            cwd: None,
            moved: None,
            program: false,
            person: false,
            nested: None,
            daemon: false,
            next: None,
        }
    }

    /// Reads a line; `after` is how much of the file comes after it.
    fn line(&mut self, line: &str, after: u64) {
        let Ok(row) = serde_json::from_str::<ClaudeRow>(line) else {
            return;
        };
        let side = yes(&row.is_sidechain);
        // A branch starts with copies of the rows it left from, with their
        // old times: those days are the other conversation's.
        if !row.forked_from.is_object() {
            self.times.add(&row.timestamp);
        }
        keep_first(&mut self.cwd, &row.cwd);
        if let Some(e) = text(&row.entrypoint) {
            let program = ["sdk-cli", "sdk-ts", "sdk-py"].contains(&e);
            self.program |= program;
            self.person |= !program;
        }
        if line.contains("\"parentUuid\":") {
            let nested = yes(&row.nested_session);
            match &mut self.nested {
                Some((_, last)) => *last = nested,
                first => {
                    *first = Some((nested, nested));
                    self.daemon = is(&row.session_kind, &["daemon", "daemon-worker"]);
                }
            }
        }
        match text(&row.kind).unwrap_or("") {
            "custom-title" => {
                self.name = (text(&row.custom_title).map(str::to_owned), after < TAIL);
            }
            "ai-title" => keep_last(&mut self.made, &row.ai_title),
            "last-prompt" => keep_last(&mut self.last_prompt, &row.last_prompt),
            "summary" => keep_last(&mut self.summary, &row.summary),
            "relocated" => keep_last(&mut self.moved, &row.relocated_cwd),
            "continued-in" => {
                let next = text(&row.continued_in_session_id);
                self.next = next.filter(|id| is_uuid(id)).map(str::to_owned);
            }
            "user" if !side => {
                self.spoken = true;
                // Most are tool results, and large.
                if self.wants_prompt() && !line.contains("\"tool_result\"") {
                    self.asked(line);
                }
            }
            "attachment" if self.wants_prompt() && line.contains("\"queued_command\"") => {
                self.asked(line);
            }
            "assistant" if !side => {
                self.spoken = true;
                // It went on here after all.
                if self.next.is_some() && claude_answered(line) {
                    self.next = None;
                }
            }
            _ => {}
        }
    }

    fn wants_prompt(&self) -> bool {
        self.prompt.is_none() || self.next.is_some()
    }

    fn asked(&mut self, line: &str) {
        let Ok(row) = serde_json::from_str::<Value>(line) else {
            return;
        };
        match claude_prompt(&row) {
            Some(Asked::Words(t)) => {
                self.prompt.get_or_insert(t);
                self.next = None;
            }
            Some(Asked::Command(t)) => {
                self.command.get_or_insert(t);
            }
            None => {}
        }
    }

    /// The conversation, unless it is a sub-agent's or nobody said
    /// anything; `beside` is what its `custom-title.json` says.
    fn finish(self, home: &Home, id: &str, beside: Option<&str>) -> Option<Seen> {
        let (first, last) = self.times.ends?;
        if !self.spoken {
            return None;
        }
        let beside = beside
            .and_then(|t| serde_json::from_str::<ClaudeRow>(t).ok())
            .map(|r| r.custom_title);
        let (name, at_the_end) = self.name;
        // Claude Code's own order: its sidecar is newer than a name it no
        // longer repeats at the end of the log.
        let title = first_title([
            name.as_deref().filter(|_| at_the_end),
            beside.as_ref().and_then(text),
            name.as_deref(),
            self.made.as_deref(),
            self.prompt.as_deref(),
            self.last_prompt.as_deref(),
            self.summary.as_deref(),
            self.command.as_deref(),
        ]);
        Some(Seen {
            talk: Talk {
                tool: Tool::Claude,
                accounts: vec![home.account.clone()],
                id: id.to_owned(),
                title,
                folder: self.moved.or(self.cwd).map(PathBuf::from),
                first,
                last,
                active: self.times.active,
                older: Vec::new(),
                automatic: (self.program && !self.person)
                    || self.daemon
                    || self.nested == Some((true, true)),
            },
            next: self.next.filter(|n| n != id),
        })
    }
}

/// Whether a row is an answer Claude finished.
fn claude_answered(line: &str) -> bool {
    serde_json::from_str::<Value>(line).is_ok_and(|v| {
        !v.get("isApiErrorMessage").is_some_and(yes)
            && v.pointer("/message/stop_reason")
                .is_some_and(Value::is_string)
    })
}

/// What the user asked in a row of a Claude Code log. Most rows of type
/// `user` are something else: tool results, reminders, a command's output,
/// messages from other agents, the summary after compacting.
fn claude_prompt(row: &Value) -> Option<Asked> {
    let has = |v: &Value, key: &str, one_of: &[&str]| v.get(key).is_some_and(|f| is(f, one_of));
    let flag = |v: &Value, key: &str| v.get(key).is_some_and(yes);
    let not_asked = [
        "isMeta",
        "isCompactSummary",
        "isSidechain",
        "isVisibleInTranscriptOnly",
    ];
    if not_asked.iter().any(|k| flag(row, k))
        || row.get("toolUseResult").is_some_and(|r| !r.is_null())
    {
        return None;
    }
    let (content, origin) = if has(row, "type", &["user"]) {
        (row.pointer("/message/content")?, row.get("origin"))
    } else {
        // Typed while it worked.
        let a = row.get("attachment")?;
        let typed = a.get("commandMode").is_none() || has(a, "commandMode", &["prompt", "bash"]);
        if !has(a, "type", &["queued_command"]) || !typed || flag(a, "isMeta") {
            return None;
        }
        (a.get("prompt")?, a.get("origin"))
    };
    // Older rows do not say where they are from.
    if origin.is_some_and(|o| o.get("kind").is_some() && !has(o, "kind", &["human"])) {
        return None;
    }
    let texts: Vec<&str> = match content {
        Value::String(s) => vec![s],
        Value::Array(blocks) => {
            if blocks.iter().any(|b| has(b, "type", &["tool_result"])) {
                return None;
            }
            blocks
                .iter()
                .filter(|b| has(b, "type", &["text"]))
                .filter_map(|b| b.get("text")?.as_str())
                .collect()
        }
        _ => return None,
    };
    let mut command = None;
    // Each on its own: an editor puts what it adds before the user's words.
    for t in texts {
        let t = without_paste_marks(t);
        let t = t.trim();
        if let Some(name) = between(t, "<command-name>", "</command-name>") {
            // `/fix the login form`: what follows it says what was asked.
            match between(t, "<command-args>", "</command-args>") {
                Some(rest) if !rest.is_empty() => {
                    return Some(Asked::Words(format!("{name} {rest}")));
                }
                _ => command.get_or_insert_with(|| name.to_owned()),
            };
        } else if let Some(typed) = between(t, "<bash-input>", "</bash-input>") {
            return Some(Asked::Words(format!("! {typed}")));
        } else if !t.is_empty()
            && !starts_with_tag(t)
            && !t.starts_with("[Request interrupted by user")
        {
            return Some(Asked::Words(t.to_owned()));
        }
    }
    command.map(Asked::Command)
}

/// Whether `text` starts with a tag in small letters, as what Claude Code
/// puts in a user's row does (`<system-reminder>`).
fn starts_with_tag(text: &str) -> bool {
    let Some(name) = text.strip_prefix('<') else {
        return false;
    };
    let end = name.trim_start_matches(|c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    name.starts_with(|c: char| c.is_ascii_lowercase())
        && end.starts_with(|c: char| c == '>' || c.is_whitespace())
}

/// `text` without the marks around what was pasted into it:
/// `<pasted_content id="1a2b">`, a line each, and `</pasted_content …>`.
fn without_paste_marks(text: &str) -> String {
    const OPEN: &str = "<pasted_content id=\"";
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(OPEN) {
        out.push_str(&rest[..at]);
        rest = &rest[at + OPEN.len()..];
        let id = rest
            .get(..4)
            .filter(|id| id.bytes().all(|b| b.is_ascii_hexdigit()));
        let body = id.and_then(|id| Some((id, rest[4..].strip_prefix("\">\n")?)));
        let Some((id, body)) = body else {
            out.push_str(OPEN);
            continue;
        };
        let close = format!("</pasted_content id=\"{id}\">");
        let (pasted, after) = body.split_once(&close).unwrap_or((body, ""));
        out.push(' ');
        out.push_str(pasted);
        out.push(' ');
        rest = after;
    }
    out.push_str(rest);
    out
}

/// A row of a Codex log, without its payload.
#[derive(Default, Deserialize)]
#[serde(default)]
struct CodexRow {
    timestamp: Value,
    #[serde(rename = "type")]
    kind: Value,
}

/// What a Codex log says.
struct CodexLog {
    times: Times,
    /// The first `session_meta`; a fork copies its parent's after it.
    meta: Option<CodexMeta>,
    spoken: bool,
    prompt: Option<String>,
}

struct CodexMeta {
    id: Option<String>,
    folder: Option<String>,
    /// A sub-agent's, or one Codex started for itself.
    own: bool,
    automatic: bool,
}

impl CodexLog {
    fn new(range: Range) -> Self {
        Self {
            times: Times::new(range),
            meta: None,
            spoken: false,
            prompt: None,
        }
    }

    fn line(&mut self, line: &str) {
        let Ok(row) = serde_json::from_str::<CodexRow>(line) else {
            return;
        };
        self.times.add(&row.timestamp);
        match text(&row.kind).unwrap_or("") {
            "session_meta" if self.meta.is_none() => {
                self.meta = serde_json::from_str(line).ok().as_ref().map(codex_meta);
            }
            "event_msg" | "response_item" => {
                self.spoken = true;
                if self.prompt.is_none()
                    && (line.contains("\"user_message\"") || line.contains("\"UserMessage\""))
                {
                    self.prompt = serde_json::from_str(line)
                        .ok()
                        .as_ref()
                        .and_then(codex_prompt);
                }
            }
            _ => {}
        }
    }

    /// The conversation, unless it is one of Codex's own or nobody said
    /// anything; `id` is the one in the file's name, and `names` has the
    /// names of those that have one.
    fn finish(self, home: &Home, id: &str, names: &HashMap<String, String>) -> Option<Seen> {
        let (first, last) = self.times.ends?;
        let (own, automatic, said, folder) = self.meta.map_or((false, false, None, None), |m| {
            (m.own, m.automatic, m.id, m.folder)
        });
        if own || !self.spoken {
            return None;
        }
        let id = said
            .filter(|i| is_id(i))
            .or_else(|| Some(id.to_owned()).filter(|i| is_id(i)))?;
        Some(Seen {
            talk: Talk {
                tool: Tool::Codex,
                accounts: vec![home.account.clone()],
                title: first_title([names.get(&id).map(String::as_str), self.prompt.as_deref()]),
                id,
                folder: folder.map(PathBuf::from),
                first,
                last,
                active: self.times.active,
                older: Vec::new(),
                automatic,
            },
            next: None,
        })
    }
}

/// What a `session_meta` row says.
fn codex_meta(row: &Value) -> CodexMeta {
    let field = |key: &str| {
        row.pointer("/payload")
            .and_then(|p| p.get(key))
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .map(str::to_owned)
    };
    CodexMeta {
        id: field("id"),
        folder: field("cwd"),
        own: codex_own(row.pointer("/payload/source")),
        automatic: field("source").is_some_and(|s| s == "exec" || s == "mcp"),
    }
}

/// What the user asked in an `event_msg` row, in either form. The messages
/// in `response_item` rows are never read: Codex puts its own words among
/// them (instructions, the environment, commands' output).
fn codex_prompt(row: &Value) -> Option<String> {
    /// What an editor puts before the user's words ends here.
    const REQUEST: &str = "## My request for Codex:";
    if row.get("type")?.as_str()? != "event_msg" {
        return None;
    }
    let payload = row.get("payload")?;
    let text = match payload.get("type")?.as_str()? {
        "user_message" => payload.get("message")?.as_str()?.to_owned(),
        "item_completed" => {
            let item = payload.get("item")?;
            if item.get("type")?.as_str()? != "UserMessage" {
                return None;
            }
            item.get("content")?
                .as_array()?
                .iter()
                .filter(|part| part.get("type").is_some_and(|t| is(t, &["text"])))
                .filter_map(|part| part.get("text")?.as_str())
                .collect()
        }
        _ => return None,
    };
    let asked = text
        .split_once(REQUEST)
        .map_or(text.as_str(), |(_, asked)| asked);
    Some(asked.trim().to_owned()).filter(|t| !t.is_empty())
}

/// The names of an account's Codex conversations, by id: the last line for
/// one counts, and an empty name takes it back.
fn codex_names(home: &Path) -> HashMap<String, String> {
    let mut names = HashMap::new();
    let index = home.join("session_index.jsonl");
    if std::fs::symlink_metadata(&index).is_ok_and(|m| m.is_file())
        && let Ok(file) = File::open(&index)
    {
        let read = each_line(file.take(CAPS.file), CAPS.line, &mut |line, _| {
            codex_name(line, &mut names);
            true
        });
        if let Err(e) = read {
            tracing::debug!("reading Codex's names: {e}");
        }
    }
    names
}

fn codex_name(line: &str, names: &mut HashMap<String, String>) {
    #[derive(Default, Deserialize)]
    #[serde(default)]
    struct Named {
        id: Value,
        thread_name: Value,
    }
    let Ok(named) = serde_json::from_str::<Named>(line) else {
        return;
    };
    if let Some(id) = text(&named.id) {
        match text(&named.thread_name) {
            Some(name) => names.insert(id.to_owned(), name.to_owned()),
            None => names.remove(id),
        };
    }
}

/// The words of a message: a string, a part, or a list of them. Parts that
/// are no text (a tool's answer, an image) are passed over.
fn gemini_words(content: &Value) -> String {
    match content {
        Value::String(t) => t.clone(),
        Value::Array(parts) => parts.iter().map(gemini_words).collect(),
        Value::Object(part) => part
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        _ => String::new(),
    }
}

/// A record of a Gemini CLI log: a message, the session's own fields, or a
/// change to those (`$set`). The old form is one record with all messages.
/// `$patch` and `$rewindTo` change what the model sees, not what was asked
/// first, and are not read.
#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct GeminiRecord {
    session_id: Value,
    /// `main` or `subagent`.
    kind: Value,
    start_time: Value,
    last_updated: Value,
    summary: Value,
    messages: GeminiMessages,
    #[serde(rename = "$set")]
    set: Option<Box<GeminiRecord>>,
    timestamp: Value,
    /// Who a message is from.
    #[serde(rename = "type")]
    from: Value,
    content: Value,
    /// What the user typed, where that is not what the model got.
    display_content: Value,
}

/// The messages of a record, each reduced to what the list needs as it is
/// read: there can be millions, and a record takes a thousand times the
/// memory of an empty one in the file.
#[derive(Default)]
struct GeminiMessages {
    /// The first thing asked.
    prompt: Option<String>,
    /// When somebody said something.
    said: Vec<i64>,
}

impl GeminiMessages {
    fn add(&mut self, m: GeminiRecord) {
        if self.prompt.is_none() {
            self.prompt = gemini_prompt(&m).or_else(|| m.messages.prompt.clone());
        }
        self.said.extend(m.messages.said.iter().copied());
        if gemini_said(&m) {
            // Without a time it still says that somebody spoke.
            self.said.push(seconds(&m.timestamp).unwrap_or(0));
        }
    }
}

impl<'de> Deserialize<'de> for GeminiMessages {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Each;
        impl<'de> serde::de::Visitor<'de> for Each {
            type Value = GeminiMessages;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a list of messages")
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut all: A,
            ) -> Result<GeminiMessages, A::Error> {
                let mut out = GeminiMessages::default();
                while let Some(m) = all.next_element::<GeminiRecord>()? {
                    out.add(m);
                }
                Ok(out)
            }
        }
        d.deserialize_seq(Each)
    }
}

/// What a Gemini CLI log says.
struct GeminiLog {
    times: Times,
    /// When the session began, for one whose messages have no time.
    began: Option<i64>,
    id: Option<String>,
    sub_agent: bool,
    spoken: bool,
    summary: Option<String>,
    prompt: Option<String>,
}

impl GeminiLog {
    fn new(range: Range) -> Self {
        Self {
            times: Times::new(range),
            began: None,
            id: None,
            sub_agent: false,
            spoken: false,
            summary: None,
            prompt: None,
        }
    }

    fn line(&mut self, line: &str) {
        if let Ok(record) = serde_json::from_str(line) {
            self.record(record);
        }
    }

    fn record(&mut self, r: GeminiRecord) {
        self.began = self.began.or_else(|| seconds(&r.start_time));
        keep_last(&mut self.id, &r.session_id);
        keep_last(&mut self.summary, &r.summary);
        self.sub_agent |= is(&r.kind, &["subagent"]);
        let set = r.set;
        let mut all = r.messages;
        all.add(GeminiRecord {
            messages: GeminiMessages::default(),
            set: None,
            timestamp: r.timestamp,
            from: r.from,
            content: r.content,
            display_content: r.display_content,
            ..GeminiRecord::default()
        });
        self.spoken |= !all.said.is_empty();
        for t in all.said {
            self.times.at(t);
        }
        if self.prompt.is_none() {
            self.prompt = all.prompt;
        }
        if let Some(set) = set {
            self.record(*set);
        }
    }

    fn finish(mut self, home: &Home, folder: Option<&str>) -> Option<Seen> {
        if self.times.ends.is_none()
            && let Some(t) = self.began
        {
            self.times.at(t);
        }
        let (first, last) = self.times.ends?;
        // It starts a log before anybody says anything.
        if self.sub_agent || !self.spoken {
            return None;
        }
        Some(Seen {
            talk: Talk {
                tool: Tool::Gemini,
                accounts: vec![home.account.clone()],
                id: self.id.filter(|i| is_id(i))?,
                title: first_title([self.summary.as_deref(), self.prompt.as_deref()]),
                folder: folder.map(PathBuf::from),
                first,
                last,
                active: self.times.active,
                older: Vec::new(),
                automatic: false,
            },
            next: None,
        })
    }
}

/// Whether somebody said something in a message: the model in words, or the
/// user more than what Gemini CLI adds at every start.
fn gemini_said(message: &GeminiRecord) -> bool {
    let words = gemini_words(&message.content);
    let words = words.trim();
    let added = ["<session_context>", "<hook_context>"];
    is(&message.from, &["user", "gemini"])
        && !words.is_empty()
        && !added.iter().any(|a| words.starts_with(a))
}

/// What the user asked in a message: not a command (`/…`, `?`), nor what
/// Gemini CLI adds about the session and from hooks. Tools' answers are
/// messages from the user too, without words.
fn gemini_prompt(message: &GeminiRecord) -> Option<String> {
    if !is(&message.from, &["user"]) {
        return None;
    }
    let sent = gemini_words(&message.content);
    let sent = sent.trim();
    let added = ["/", "?", "<session_context>", "<hook_context>"];
    if sent.is_empty() || added.iter().any(|start| sent.starts_with(start)) {
        return None;
    }
    let typed = gemini_words(&message.display_content);
    let typed = typed.trim();
    Some(if typed.is_empty() { sent } else { typed }.to_owned())
}

/// Any text through the parsers, for the fuzzer: `tool` picks one.
#[doc(hidden)]
pub fn fuzz(tool: u8, text: &str) {
    let range = Range {
        since: 0,
        until: i64::MAX,
        newest: i64::MAX,
    };
    let tool = Tool::ALL[usize::from(tool) % Tool::ALL.len()];
    let home = Home {
        tool,
        account: DEFAULT.to_owned(),
        dir: PathBuf::new(),
    };
    let lines = |each: &mut dyn FnMut(&str, u64)| {
        let size = text.len() as u64;
        // Reading memory does not fail.
        let _ = each_line(text.as_bytes(), 1024, &mut |line, read| {
            each(line, size - read);
            true
        });
    };
    let mut seen = Vec::new();
    match tool {
        Tool::Claude => {
            // Twice: the second went on in the first, and the other way round.
            let ids = ["a", "b"].map(|c| c.repeat(36));
            for (id, next) in [(&ids[0], &ids[1]), (&ids[1], &ids[0])] {
                let mut log = ClaudeLog::new(range);
                lines(&mut |line, after| log.line(line, after));
                if let Some(mut s) = log.finish(&home, id, Some(text)) {
                    s.next = s.next.map(|_| next.clone());
                    seen.push(s);
                }
            }
        }
        Tool::Codex => {
            let mut names = HashMap::new();
            let mut log = CodexLog::new(range);
            lines(&mut |line, _| {
                codex_name(line, &mut names);
                log.line(line);
            });
            let id = codex_thread(text).unwrap_or("id");
            seen.extend(log.finish(&home, id, &names));
        }
        Tool::Gemini => {
            let mut log = GeminiLog::new(range);
            lines(&mut |line, _| log.line(line));
            if let Ok(record) = serde_json::from_str(text) {
                log.record(record);
            }
            seen.extend(log.finish(&home, Some(text)));
        }
    }
    let title = title(text);
    assert!(title.chars().count() <= TITLE && !title.contains(char::is_control));
    for t in joined(seen) {
        assert!(t.first <= t.last && is_id(&t.id) && t.title.chars().count() <= TITLE);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::{Duration, SystemTime};

    const A: &str = "aaaaaaaa-1111-4222-8333-444444444444";
    const B: &str = "bbbbbbbb-1111-4222-8333-444444444444";
    const C: &str = "cccccccc-1111-4222-8333-444444444444";
    const DAY_START: &str = "2026-11-04T00:00:00Z";
    const NEXT_DAY: &str = "2026-11-05T00:00:00Z";

    fn t(stamp: &str) -> i64 {
        stamp
            .parse::<jiff::Timestamp>()
            .expect("a time")
            .as_second()
    }

    fn slot(stamp: &str) -> i64 {
        t(stamp) / SLOT
    }

    /// Accounts' folders with logs the tests make up.
    struct World(tempfile::TempDir);

    impl World {
        fn new() -> Self {
            Self(tempfile::tempdir().expect("tempdir"))
        }

        fn home(&self, tool: Tool, account: &str) -> Home {
            Home {
                tool,
                account: account.to_owned(),
                dir: self.0.path().join(account),
            }
        }

        fn write(&self, path: &str, text: &str) -> PathBuf {
            let path = self.0.path().join(path);
            std::fs::create_dir_all(path.parent().expect("a folder")).expect("mkdir");
            std::fs::write(&path, text).expect("write");
            changed(&path, NEXT_DAY);
            path
        }

        fn claude(&self, account: &str, id: &str, rows: &[Value]) -> PathBuf {
            self.write(&format!("{account}/projects/-w-app/{id}.jsonl"), &log(rows))
        }

        fn codex(&self, ids: &str, rows: &[Value]) -> PathBuf {
            let path = format!("me/sessions/2026/11/04/rollout-2026-11-04T10-00-00-{ids}.jsonl");
            self.write(&path, &log(rows))
        }

        fn gemini(&self, name: &str, rows: &[Value]) -> PathBuf {
            self.write(&format!("me/tmp/app/chats/{name}"), &log(rows))
        }

        /// The conversations of 4 November (UTC).
        fn day(&self, tool: Tool, accounts: &[&str]) -> Found {
            let homes: Vec<Home> = accounts.iter().map(|a| self.home(tool, a)).collect();
            list(&homes, t(DAY_START), t(NEXT_DAY))
        }

        fn only(&self, tool: Tool) -> Talk {
            let found = self.day(tool, &["me"]);
            assert_eq!(found.skipped, 0);
            let [talk] = found.talks.as_slice() else {
                panic!("one conversation, not {:?}", found.talks);
            };
            talk.clone()
        }
    }

    fn changed(path: &Path, stamp: &str) {
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(t(stamp).unsigned_abs());
        File::options()
            .write(true)
            .open(path)
            .and_then(|f| f.set_modified(at))
            .expect("set the time");
    }

    fn log(rows: &[Value]) -> String {
        rows.iter().map(|r| format!("{r}\n")).collect()
    }

    fn user(at: &str, words: &str) -> Value {
        json!({
            "type": "user", "parentUuid": null, "isSidechain": false,
            "timestamp": at, "cwd": "/w/app", "entrypoint": "cli",
            "message": { "role": "user", "content": words },
        })
    }

    fn answer(at: &str) -> Value {
        json!({
            "type": "assistant", "parentUuid": "x", "isSidechain": false,
            "timestamp": at, "cwd": "/w/app", "entrypoint": "cli",
            "message": {
                "stop_reason": "end_turn",
                "content": [{ "type": "text", "text": "Done." }],
            },
        })
    }

    fn with(mut row: Value, key: &str, value: Value) -> Value {
        row[key] = value;
        row
    }

    #[test]
    fn a_claude_title_is_the_best_there_is() {
        let w = World::new();
        let at = "2026-11-04T10:00:00Z";
        // Each better than the ones before it.
        let sources = [
            (user(at, "<command-name>/review</command-name>"), "/review"),
            (
                json!({ "type": "summary", "summary": "a summary" }),
                "a summary",
            ),
            (
                json!({ "type": "last-prompt", "lastPrompt": "the last" }),
                "the last",
            ),
            (user(at, "the first"), "the first"),
            (json!({ "type": "ai-title", "aiTitle": "made" }), "made"),
            (
                json!({ "type": "custom-title", "customTitle": "named" }),
                "named",
            ),
        ];
        let mut rows = vec![answer(at)];
        for (row, title) in sources {
            rows.push(row);
            // The order of the rows does not matter.
            for reverse in [false, true] {
                let mut rows = rows.clone();
                if reverse {
                    rows.reverse();
                }
                w.claude("me", A, &rows);
                assert_eq!(w.only(Tool::Claude).title, title);
            }
        }
        // The newest of each, and the first prompt.
        rows.push(json!({ "type": "custom-title", "customTitle": "named again" }));
        rows.push(user(at, "the second"));
        w.claude("me", A, &rows);
        assert_eq!(w.only(Tool::Claude).title, "named again");
        // The user took the name back.
        rows.push(json!({ "type": "custom-title", "customTitle": "" }));
        w.claude("me", A, &rows);
        assert_eq!(w.only(Tool::Claude).title, "made");
        // The name can be in a file beside the log.
        w.write(
            &format!("me/projects/-w-app/{A}/custom-title.json"),
            r#"{"customTitle":"beside"}"#,
        );
        assert_eq!(w.only(Tool::Claude).title, "beside");
        rows.push(json!({ "type": "custom-title", "customTitle": "at the end" }));
        w.claude("me", A, &rows);
        assert_eq!(w.only(Tool::Claude).title, "at the end");
        // Claude Code repeats a name at the end; one that is far up is old.
        rows.push(json!({ "type": "system", "content": "x".repeat(70_000) }));
        w.claude("me", A, &rows);
        assert_eq!(w.only(Tool::Claude).title, "beside");
        // Nothing says what it was about.
        w.claude("me", A, &[answer(at)]);
        std::fs::remove_dir_all(w.0.path().join("me/projects/-w-app").join(A)).expect("remove");
        assert_eq!(w.only(Tool::Claude).title, "");
    }

    #[test]
    fn what_claude_code_added_is_no_prompt() {
        let at = "2026-11-04T10:00:00Z";
        let blocks = |blocks: Value| with(user(at, ""), "message", json!({ "content": blocks }));
        let queued = |a: Value| json!({ "type": "attachment", "attachment": a });
        for (what, row) in [
            ("a reminder", with(user(at, "x"), "isMeta", json!(true))),
            (
                "the summary after compacting",
                with(user(at, "x"), "isCompactSummary", json!(true)),
            ),
            (
                "a sub-agent's",
                with(user(at, "x"), "isSidechain", json!(true)),
            ),
            (
                "only shown",
                with(user(at, "x"), "isVisibleInTranscriptOnly", json!(true)),
            ),
            (
                "a tool's result",
                blocks(
                    json!([{ "type": "tool_result", "content": "x" }, { "type": "text", "text": "x" }]),
                ),
            ),
            (
                "a tool's result, by its details",
                with(user(at, "x"), "toolUseResult", json!({ "stdout": "" })),
            ),
            (
                "from a task",
                with(
                    user(at, "x"),
                    "origin",
                    json!({ "kind": "task-notification" }),
                ),
            ),
            (
                "from another agent",
                with(user(at, "x"), "origin", json!({ "kind": "peer" })),
            ),
            ("a tag", user(at, "<system-reminder>x</system-reminder>")),
            (
                "a tag with more",
                user(at, " <task-notification id=\"1\">x"),
            ),
            ("a command's output", user(at, "<local-command-stdout>x")),
            (
                "an interruption",
                user(at, "[Request interrupted by user for tool use]"),
            ),
            ("nothing", user(at, " \n ")),
            ("an image", blocks(json!([{ "type": "image" }]))),
            ("no message", json!({ "type": "user" })),
            ("an answer", answer(at)),
            (
                "queued by a task",
                queued(
                    json!({ "type": "queued_command", "prompt": "x", "origin": { "kind": "task-notification" } }),
                ),
            ),
            (
                "queued, not the user's",
                queued(json!({ "type": "queued_command", "prompt": "x", "isMeta": true })),
            ),
            (
                "queued, of another kind",
                queued(
                    json!({ "type": "queued_command", "prompt": "x", "commandMode": "task-notification" }),
                ),
            ),
            (
                "another attachment",
                queued(json!({ "type": "file", "prompt": "x" })),
            ),
        ] {
            assert_eq!(claude_prompt(&row), None, "{what}");
        }
        for (row, words) in [
            (user(at, "fix it"), "fix it"),
            (
                with(user(at, "fix it"), "origin", json!({ "kind": "human" })),
                "fix it",
            ),
            // An editor's part before the user's.
            (
                blocks(json!([
                    { "type": "text", "text": "<ide_opened_file>a.rs</ide_opened_file>" },
                    { "type": "text", "text": "fix it" },
                ])),
                "fix it",
            ),
            (
                user(
                    at,
                    "<pasted_content id=\"1a2b\">\nan error\n</pasted_content id=\"1a2b\">\nfix it",
                ),
                "an error\n \nfix it",
            ),
            (user(at, "<pasted_content id=\"1a2b\">\ncut"), "cut"),
            (user(at, "<bash-input> ls </bash-input>"), "! ls"),
            (user(at, "<Foo> is not found"), "<Foo> is not found"),
            (user(at, "< 3 lines"), "< 3 lines"),
            (
                queued(
                    json!({ "type": "queued_command", "prompt": "also this", "commandMode": "prompt" }),
                ),
                "also this",
            ),
        ] {
            assert_eq!(claude_prompt(&row), Some(Asked::Words(words.into())));
        }
        let command = "<command-message>r</command-message><command-name>/r</command-name>";
        assert_eq!(
            claude_prompt(&user(at, command)),
            Some(Asked::Command("/r".into()))
        );
        let with_words = format!("{command}<command-args>the login form</command-args>");
        assert_eq!(
            claude_prompt(&user(at, &with_words)),
            Some(Asked::Words("/r the login form".into()))
        );
    }

    #[test]
    fn only_conversations_of_claude_code_are_listed() {
        let w = World::new();
        let at = "2026-11-04T10:00:00Z";
        let rows = [user(at, "hello")];
        let side = [with(user(at, "look at a.rs"), "isSidechain", json!(true))];
        w.claude("me", A, &rows);
        w.claude("me", B, &side);
        w.claude("me", &format!("{A}.orphaned-1700-ab"), &rows);
        w.claude("me", "agent-a1b2c3", &rows);
        w.claude("me", "notes", &rows);
        w.claude("me", &format!("{A}/subagents/{C}"), &side);
        w.write(
            &format!("me/projects/-w-app/{A}.jsonl.superseded-1700"),
            &log(&rows),
        );
        // Opened, but nobody said anything.
        w.claude("me", C, &[json!({ "type": "system", "timestamp": at })]);
        let talk = w.only(Tool::Claude);
        assert_eq!((talk.id.as_str(), talk.automatic), (A, false));
        assert_eq!(talk.folder.as_deref(), Some(Path::new("/w/app")));
    }

    #[test]
    fn a_program_talking_to_claude_is_marked() {
        let at = "2026-11-04T10:00:00Z";
        let nested = |yes: bool| {
            let row = with(user(at, "x"), "userType", json!("external"));
            with(row, "nestedSession", json!(yes))
        };
        for (rows, automatic) in [
            (
                vec![with(user(at, "x"), "entrypoint", json!("sdk-cli"))],
                true,
            ),
            (
                vec![with(user(at, "x"), "entrypoint", json!("sdk-py"))],
                true,
            ),
            // The first says who began it.
            (
                vec![
                    user(at, "x"),
                    with(user(at, "x"), "entrypoint", json!("sdk-ts")),
                ],
                false,
            ),
            (
                vec![with(user(at, "x"), "sessionKind", json!("daemon"))],
                true,
            ),
            (
                vec![with(user(at, "x"), "entrypoint", json!("claude-vscode"))],
                false,
            ),
            (vec![nested(true), nested(true)], true),
            (vec![nested(true), nested(false)], false),
        ] {
            let w = World::new();
            w.claude("me", A, &rows);
            assert_eq!(w.only(Tool::Claude).automatic, automatic, "{rows:?}");
        }
    }

    #[test]
    fn a_conversation_is_active_where_it_has_records() {
        let w = World::new();
        // Not in order, over two days; one time is broken, two are absurd.
        let rows = [
            user("2026-11-04T23:59:59.900Z", "late"),
            answer("2026-11-05T00:00:00Z"),
            answer("2026-11-03T22:10:00Z"),
            answer("2026-11-04T10:14:59Z"),
            answer("2026-11-04T10:15:00Z"),
            answer("1999-01-01T00:00:00Z"),
            answer("2199-01-01T00:00:00Z"),
            answer("yesterday"),
        ];
        w.claude("me", A, &rows);
        let talk = w.only(Tool::Claude);
        assert_eq!(talk.first, t("2026-11-03T22:10:00Z"));
        assert_eq!(talk.last, t("2026-11-05T00:00:00Z"));
        let slots = [
            slot("2026-11-04T10:00:00Z"),
            slot("2026-11-04T10:15:00Z"),
            slot("2026-11-04T23:45:00Z"),
        ];
        assert_eq!(talk.active, BTreeSet::from(slots));
        // Both days, asked for together.
        let homes = [w.home(Tool::Claude, "me")];
        let both = list(&homes, t("2026-11-03T00:00:00Z"), t("2026-11-06T00:00:00Z"));
        assert_eq!(both.talks[0].active.len(), 5);
        // A day without records, though the file changed since.
        let none = list(&homes, t("2026-11-02T00:00:00Z"), t("2026-11-03T00:00:00Z"));
        assert_eq!(none, Found::default());
    }

    #[test]
    fn a_branch_is_active_from_where_it_left() {
        let w = World::new();
        let copied = |row| with(row, "forkedFrom", json!({ "sessionId": A }));
        w.claude(
            "me",
            B,
            &[
                copied(user("2026-11-01T10:00:00Z", "the plan")),
                copied(answer("2026-11-04T08:00:00Z")),
                user("2026-11-04T10:00:00Z", "another way"),
            ],
        );
        let talk = w.only(Tool::Claude);
        assert_eq!(talk.title, "the plan");
        assert_eq!(talk.first, t("2026-11-04T10:00:00Z"));
        assert_eq!(talk.active, BTreeSet::from([slot("2026-11-04T10:00:00Z")]));
    }

    #[test]
    fn a_conversation_two_accounts_have_is_one() {
        let w = World::new();
        let begun = user("2026-11-04T10:00:00Z", "the plan");
        w.claude("work", A, std::slice::from_ref(&begun));
        w.claude("home", A, &[begun, answer("2026-11-04T12:00:00Z")]);
        w.claude("home", B, &[user("2026-11-04T11:00:00Z", "something else")]);
        let found = w.day(Tool::Claude, &["work", "home"]);
        let ids: Vec<&str> = found.talks.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, [A, B], "the newest first");
        assert_eq!(found.talks[0].accounts, ["home", "work"]);
        assert_eq!(found.talks[0].active.len(), 2);
        // Each part of it under the account it was held under.
        let held: Vec<_> = found.talks[0]
            .active
            .iter()
            .map(|s| found.talks[0].account_at(*s))
            .collect();
        assert_eq!(held, [Some("work"), Some("home")]);
        assert_eq!(found.talks[1].accounts, ["home"]);
    }

    #[test]
    fn a_conversation_that_went_on_elsewhere_is_one_with_it() {
        let went_on = |id: &str| json!({ "type": "continued-in", "continuedInSessionId": id });
        let (morning, noon) = ("2026-11-04T08:00:00Z", "2026-11-04T12:00:00Z");
        let w = World::new();
        w.claude("me", A, &[user(morning, "the plan"), went_on(B)]);
        w.claude("me", B, &[user("2026-11-04T10:00:00Z", "more"), went_on(C)]);
        w.claude("me", C, &[user(noon, "the end")]);
        let talk = w.only(Tool::Claude);
        assert_eq!((talk.id.as_str(), talk.title.as_str()), (C, "the end"));
        assert_eq!((talk.first, talk.last), (t(morning), t(noon)));
        assert_eq!(talk.active.len(), 3);
        // It is not there: what there is stays.
        std::fs::remove_file(w.0.path().join(format!("me/projects/-w-app/{C}.jsonl")))
            .expect("remove");
        assert_eq!(w.only(Tool::Claude).id, B);
        // The user went back and went on in the first one.
        w.claude(
            "me",
            A,
            &[
                user(morning, "the plan"),
                went_on(B),
                user(noon, "no, here"),
            ],
        );
        assert_eq!(w.day(Tool::Claude, &["me"]).talks.len(), 2);
        w.claude(
            "me",
            A,
            &[user(morning, "the plan"), went_on(B), answer(noon)],
        );
        assert_eq!(w.day(Tool::Claude, &["me"]).talks.len(), 2);
        // Each says it went on in the other.
        w.claude("me", A, &[user(morning, "the plan"), went_on(B)]);
        w.claude("me", B, &[user(noon, "more"), went_on(A)]);
        assert_eq!(w.day(Tool::Claude, &["me"]).talks.len(), 2);
    }

    #[test]
    fn a_conversation_moved_to_another_folder_is_listed_there() {
        let w = World::new();
        let rows = [
            user("2026-11-04T10:00:00Z", "x"),
            json!({ "type": "relocated", "relocatedCwd": "/w/other" }),
            with(user("2026-11-04T10:00:00Z", "y"), "cwd", json!("/w/third")),
        ];
        w.claude("me", A, &rows);
        let folder = w.only(Tool::Claude).folder;
        assert_eq!(folder.as_deref(), Some(Path::new("/w/other")));
        // Windows' own form.
        let windows = r"C:\Users\someone\my app";
        w.claude("me", A, &[with(rows[0].clone(), "cwd", json!(windows))]);
        let folder = w.only(Tool::Claude).folder;
        assert_eq!(folder.as_deref(), Some(Path::new(windows)));
    }

    #[test]
    fn a_title_shows_no_secret_and_hides_nothing() {
        let key = format!("ghp_{}", "a1B2c3D4".repeat(5));
        let long = "word ".repeat(1000);
        let masked = title(&format!("use {key} to push"));
        assert_eq!(masked, "use [redacted] to push");
        assert!(!title(&format!("{}{key}", "é ".repeat(48))).contains("ghp_a1"));
        assert_eq!(title("one\r\n\ttwo   three"), "one two three");
        assert_eq!(title("a\u{202e}b\u{200b}c\u{1b}[31md\u{7}"), "abc[31md");
        assert_eq!(title("\u{200b} \u{feff}"), "");
        assert_eq!(title(&long).chars().count(), TITLE);
        assert!(title(&long).ends_with("word…"));
        assert_eq!(title(&"é".repeat(100)), "é".repeat(100));
        // It stays out of logs.
        let w = World::new();
        w.claude("me", A, &[user("2026-11-04T10:00:00Z", "the quiet part")]);
        let found = w.day(Tool::Claude, &["me"]);
        assert_eq!(found.talks[0].title, "the quiet part");
        assert!(!format!("{found:?}").contains("quiet"));
    }

    #[test]
    fn what_cannot_be_read_is_passed_over() {
        let w = World::new();
        let at = "2026-11-04T10:00:00Z";
        let path = w.claude("me", A, &[]);
        let mut bytes =
            b"not json\n{\"type\":\"user\"\n[1,2]\n{\"type\":7,\"timestamp\":{}}\n".to_vec();
        bytes.extend(b"{\"type\":\"user\",\"message\":\"\xff\"}\n");
        bytes.extend(user(at, &"long ".repeat(2000)).to_string().bytes());
        bytes.push(b'\n');
        // No newline yet after the last one.
        bytes.extend(user(at, "short").to_string().bytes());
        std::fs::write(&path, &bytes).expect("write");
        let homes = [w.home(Tool::Claude, "me")];
        let range = Range::new(t(DAY_START), t(NEXT_DAY));
        let caps = |line, file, whole| Caps { line, file, whole };
        let found = list_within(&homes, range, &caps(4096, 1 << 20, 0));
        assert_eq!(found.talks[0].title, "short");
        assert_eq!(found.skipped, 0);
        // A file that is too large is counted.
        let found = list_within(&homes, range, &caps(4096, 1024, 0));
        assert!(found.talks.is_empty());
        assert_eq!(found.skipped, 1);
        // One that did not change since is not opened.
        changed(&path, "2026-11-03T23:59:59Z");
        let found = list_within(&homes, range, &caps(4096, 1024, 0));
        assert_eq!(found, Found::default());
    }

    #[cfg(unix)]
    #[test]
    fn links_are_not_followed() {
        use std::os::unix::fs::symlink;
        let w = World::new();
        // An account's folder can be a link itself.
        let log = w.claude("other", A, &[user("2026-11-04T10:00:00Z", "x")]);
        symlink(w.0.path().join("other"), w.0.path().join("linked")).expect("link");
        assert_eq!(w.day(Tool::Claude, &["linked"]).talks.len(), 1);
        let project = w.0.path().join("me/projects/-w-app");
        std::fs::create_dir_all(&project).expect("mkdir");
        symlink(&log, project.join(format!("{B}.jsonl"))).expect("link");
        let theirs = log.parent().expect("a folder");
        symlink(theirs, w.0.path().join("me/projects/-w-linked")).expect("link");
        assert_eq!(w.day(Tool::Claude, &["me"]), Found::default());
        std::fs::create_dir(w.0.path().join("third")).expect("mkdir");
        let projects = theirs.parent().expect("a folder");
        symlink(projects, w.0.path().join("third/projects")).expect("link");
        // The folder of all logs is the user's to move.
        assert_eq!(w.day(Tool::Claude, &["third"]).talks.len(), 1);
    }

    /// One begun by a script and taken over by hand is the user's.
    #[test]
    fn a_conversation_taken_over_is_no_longer_automatic() {
        let w = World::new();
        let row = |at: &str, from: &str| with(user(at, "x"), "entrypoint", json!(from));
        let rows = [
            row("2026-11-04T10:00:00Z", "sdk-cli"),
            row("2026-11-04T10:30:00Z", "cli"),
        ];
        w.claude("me", A, &rows[..1]);
        assert!(w.day(Tool::Claude, &["me"]).talks[0].automatic);
        w.claude("me", A, &rows);
        assert!(!w.day(Tool::Claude, &["me"]).talks[0].automatic);
    }

    /// Millions of messages in one object take little memory: what is kept
    /// of each is its time.
    #[test]
    fn many_messages_are_not_all_kept() {
        let mut text =
            r#"{"sessionId":"s-1","startTime":"2026-11-04T10:00:00Z","messages":["#.to_owned();
        text.push_str(&"{},".repeat(200_000));
        text.push_str(
            r#"{"type":"user","timestamp":"2026-11-04T11:00:00Z","content":"Build it"}]}"#,
        );
        let r: GeminiRecord = serde_json::from_str(&text).expect("json");
        assert_eq!(r.messages.said.len(), 1);
        assert_eq!(r.messages.prompt.as_deref(), Some("Build it"));
    }

    #[test]
    fn a_start_without_a_word_is_no_conversation() {
        let w = World::new();
        let start =
            json!({"sessionId": "s-1", "startTime": "2026-11-04T10:00:00.000Z", "kind": "main"});
        let added = json!({"id": "1", "type": "user", "timestamp": "2026-11-04T10:00:00Z",
            "content": [{"text": "<session_context>x"}]});
        let later = json!({"$set": {"lastUpdated": "2026-11-04T12:00:00Z"}});
        w.gemini(
            "session-2026-11-04T10-00-aaaaaaaa.jsonl",
            &[start.clone(), added.clone(), later.clone()],
        );
        assert_eq!(w.day(Tool::Gemini, &["me"]), Found::default());
        let asked = json!({"id": "2", "type": "user", "timestamp": "2026-11-04T10:20:00Z", "content": "Build it"});
        w.gemini(
            "session-2026-11-04T10-00-aaaaaaaa.jsonl",
            &[start, added, asked, later],
        );
        let found = w.day(Tool::Gemini, &["me"]);
        assert_eq!(found.talks[0].title, "Build it");
        // Not when it was only closed.
        assert_eq!(found.talks[0].active.len(), 1);
    }

    fn meta(source: Value) -> Value {
        json!({
            "timestamp": "2026-11-04T10:00:00.000Z", "type": "session_meta",
            "payload": { "id": "t-1", "cwd": "/w/app", "source": source },
        })
    }

    fn event(payload: Value) -> Value {
        json!({ "timestamp": "2026-11-04T10:01:00.000Z", "type": "event_msg", "payload": payload })
    }

    fn item(kind: &str, content: Value) -> Value {
        event(json!({ "type": "item_completed", "item": { "type": kind, "content": content } }))
    }

    #[test]
    fn a_codex_title_is_its_name_or_the_first_message() {
        let added = json!({
            "timestamp": "2026-11-04T10:00:01Z", "type": "response_item",
            "payload": { "type": "message", "role": "user",
                "content": [{ "type": "input_text", "text": "<environment_context>\"user_message\"" }] },
        });
        let old = event(json!({ "type": "user_message", "message": "fix the build" }));
        let new = item(
            "UserMessage",
            json!([{ "type": "image" }, { "type": "text", "text": "fix the build" }]),
        );
        for first in [old, new] {
            let w = World::new();
            let rows = [
                meta(json!("cli")),
                added.clone(),
                item(
                    "AgentMessage",
                    json!([{ "type": "Text", "text": "Hello." }]),
                ),
                event(json!({ "type": "user_message", "message": " " })),
                first,
                event(json!({ "type": "user_message", "message": "and the tests" })),
            ];
            w.codex("t-1", &rows);
            let talk = w.only(Tool::Codex);
            assert_eq!(talk.title, "fix the build");
            assert_eq!((talk.id.as_str(), talk.automatic), ("t-1", false));
            assert_eq!(talk.folder.as_deref(), Some(Path::new("/w/app")));
            // The newest name counts; an empty one takes it back.
            let name = |id: &str, name: &str| json!({ "id": id, "thread_name": name });
            let mut names = vec![name("t-1", "old"), name("t-1", "Build"), name("t-2", "x")];
            w.write("me/session_index.jsonl", &log(&names));
            assert_eq!(w.only(Tool::Codex).title, "Build");
            names.push(name("t-1", ""));
            w.write("me/session_index.jsonl", &log(&names));
            assert_eq!(w.only(Tool::Codex).title, "fix the build");
        }
        let message = "# Context\n- a.rs\n\n## My request for Codex:\nfix it";
        let row = event(json!({ "type": "user_message", "message": message }));
        assert_eq!(codex_prompt(&row).as_deref(), Some("fix it"));
    }

    #[test]
    fn codexs_own_sessions_are_left_out_and_programs_marked() {
        let said = event(json!({ "type": "user_message", "message": "x" }));
        for (source, listed) in [
            (json!("cli"), Some(false)),
            (json!("vscode"), Some(false)),
            (json!({ "custom": "atlas" }), Some(false)),
            (json!("a new one"), Some(false)),
            (json!("exec"), Some(true)),
            (json!("mcp"), Some(true)),
            (json!({ "subagent": "review" }), None),
            (json!({ "internal": "guardian" }), None),
        ] {
            let w = World::new();
            // A fork has a copy of its parent's after its own.
            w.codex(
                "t-1",
                &[meta(source.clone()), meta(json!("cli")), said.clone()],
            );
            let found = w.day(Tool::Codex, &["me"]).talks;
            assert_eq!(found.first().map(|t| t.automatic), listed, "{source}");
        }
    }

    #[test]
    fn a_codex_conversation_can_have_several_files() {
        let w = World::new();
        let said = |at: &str, words: &str| {
            let row = event(json!({ "type": "user_message", "message": words }));
            with(row, "timestamp", json!(at))
        };
        w.codex(
            "t-1",
            &[meta(json!("cli")), said("2026-11-04T10:00:00Z", "one")],
        );
        w.codex(
            "t-1_r-2",
            &[meta(json!("cli")), said("2026-11-04T12:00:00Z", "two")],
        );
        let talk = w.only(Tool::Codex);
        assert_eq!((talk.id.as_str(), talk.title.as_str()), ("t-1", "two"));
        assert_eq!(talk.last, t("2026-11-04T12:00:00Z"));
        // Without its first line, the name tells; archived ones count too.
        w.write(
            "me/archived_sessions/rollout-2026-11-01T10-00-00-t-3_r-4.jsonl",
            &log(&[said("2026-11-04T13:00:00Z", "three")]),
        );
        w.write("me/sessions/2026/11/04/notes.jsonl", "{}\n");
        let found = w.day(Tool::Codex, &["me"]);
        assert_eq!((found.talks[0].id.as_str(), found.skipped), ("t-3", 0));
        // A compressed one is counted, if it changed since.
        let old = "me/sessions/2026/10/01/rollout-2026-10-01T10-00-00-t-4.jsonl.zst";
        let old = w.write(old, "x");
        assert_eq!(w.day(Tool::Codex, &["me"]).skipped, 1);
        changed(&old, "2026-10-09T00:00:00Z");
        assert_eq!(w.day(Tool::Codex, &["me"]).skipped, 0);
    }

    fn said(from: &str, content: Value) -> Value {
        json!({ "id": "m", "timestamp": "2026-11-04T10:01:00.000Z", "type": from, "content": content })
    }

    fn session() -> Value {
        json!({
            "sessionId": "g-1", "projectHash": "h", "kind": "main",
            "startTime": "2026-11-04T10:00:00.000Z", "lastUpdated": "2026-11-04T10:00:00.000Z",
        })
    }

    #[test]
    fn a_gemini_title_is_the_summary_or_the_first_message() {
        let w = World::new();
        w.write("me/tmp/app/.project_root", "/w/app\n");
        let mut rows = vec![
            session(),
            said("info", json!("Update available")),
            said("user", json!([{ "text": "<session_context>x" }])),
            said("user", json!("/help")),
            said("user", json!("?")),
            said(
                "user",
                json!([{ "functionResponse": { "response": { "output": "x" } } }]),
            ),
            said(
                "gemini",
                json!([{ "text": "hm", "thought": true }, { "text": "Hello." }]),
            ),
            said("user", json!([{ "text": "fix " }, { "text": "the build" }])),
            said("user", json!("and the tests")),
        ];
        w.gemini("session-2026-11-04T10-00-g.jsonl", &rows);
        let talk = w.only(Tool::Gemini);
        assert_eq!(
            (talk.id.as_str(), talk.title.as_str()),
            ("g-1", "fix the build")
        );
        assert_eq!(talk.folder.as_deref(), Some(Path::new("/w/app")));
        rows.push(json!({ "$set": { "summary": "Build", "lastUpdated": "2026-11-04T10:30:00Z" } }));
        rows.push(json!({ "$rewindTo": "m" }));
        rows.push(json!({ "$patch": { "id": "m", "content": "changed" } }));
        w.gemini("session-2026-11-04T10-00-g.jsonl", &rows);
        let talk = w.only(Tool::Gemini);
        assert_eq!(talk.title, "Build");
        // When somebody last said something, not when it was closed.
        assert_eq!(talk.last, t("2026-11-04T10:01:00Z"));
        // What the user typed, not what it became.
        let typed = with(
            said("user", json!("@a.rs + 900 lines")),
            "displayContent",
            json!("look at @a.rs"),
        );
        let typed = serde_json::from_value(typed).expect("a message");
        assert_eq!(gemini_prompt(&typed).as_deref(), Some("look at @a.rs"));
    }

    #[test]
    fn geminis_older_forms_are_read() {
        let w = World::new();
        w.write(
            "me/projects.json",
            &json!({ "projects": { "/w/app": "app", "/w/b": "b" } }).to_string(),
        );
        let whole = with(
            session(),
            "messages",
            json!([said("user", json!("the old form"))]),
        );
        let name = "session-2026-11-04T10-00-g.json";
        w.write(
            &format!("me/tmp/app/chats/{name}"),
            &serde_json::to_string_pretty(&whole).expect("json"),
        );
        let talk = w.only(Tool::Gemini);
        assert_eq!(talk.title, "the old form");
        assert_eq!(talk.folder.as_deref(), Some(Path::new("/w/app")));
        // Resumed, it is copied to the new form beside it.
        let more = json!({ "$set": { "messages": [said("user", json!("the old form"))] } });
        w.gemini(&format!("{name}l"), &[session(), more]);
        assert_eq!(w.only(Tool::Gemini).accounts, ["me"]);
        // A broken one is counted.
        w.write("me/tmp/app/chats/session-2.json", "{\"messages\":");
        assert_eq!(w.day(Tool::Gemini, &["me"]).skipped, 1);
    }

    #[test]
    fn only_conversations_of_gemini_are_listed() {
        let w = World::new();
        let hello = said("user", json!("hello"));
        w.gemini("session-1.jsonl", &[session()]);
        w.gemini("g-1/sub.jsonl", &[session(), hello.clone()]);
        w.gemini("other.jsonl", &[session(), hello.clone()]);
        let sub = with(session(), "kind", json!("subagent"));
        w.gemini("session-2.jsonl", &[sub, hello.clone()]);
        // An id that would be an option in a command.
        let option = with(session(), "sessionId", json!("--yolo"));
        w.gemini("session-3.jsonl", &[option, hello]);
        assert_eq!(w.day(Tool::Gemini, &["me"]), Found::default());
    }

    #[test]
    fn every_account_with_a_folder_has_a_home() {
        let w = World::new();
        let user = w.0.path().join("user");
        for d in [".claude", ".config/claude", ".codex"] {
            std::fs::create_dir_all(user.join(d)).expect("mkdir");
        }
        let found = |all: Option<&Accounts>, vars: &[(&str, &Path)]| {
            let get = |k: &str| {
                let (_, v) = vars.iter().find(|(name, _)| *name == k)?;
                Some(v.display().to_string())
            };
            let homes = homes(all, &get, Some(&user));
            homes
                .into_iter()
                .map(|h| (h.tool, h.account, h.dir))
                .collect::<Vec<_>>()
        };
        let default = |tool: Tool, dir: PathBuf| (tool, DEFAULT.to_owned(), dir);
        assert_eq!(
            found(None, &[]),
            [
                default(Tool::Claude, user.join(".claude")),
                default(Tool::Claude, user.join(".config/claude")),
                default(Tool::Codex, user.join(".codex")),
            ],
            "no Gemini CLI here"
        );
        w.write(
            "data/accounts/accounts.toml",
            "[accounts.claude.work]\n[accounts.claude.gone]\n[accounts.gemini.work]\n",
        );
        let accounts = w.0.path().join("data/accounts");
        let work = accounts.join("claude/work");
        let gemini = accounts.join("gemini/work/.gemini");
        for d in [&work, &gemini] {
            std::fs::create_dir_all(d).expect("mkdir");
        }
        let all = Accounts::load(&w.0.path().join("data")).expect("accounts");
        // In a window of the work account, `default` is where it is without.
        assert_eq!(
            found(Some(&all), &[("CLAUDE_CONFIG_DIR", &work)]),
            [
                default(Tool::Claude, user.join(".claude")),
                default(Tool::Claude, user.join(".config/claude")),
                (Tool::Claude, "work".to_owned(), work),
                default(Tool::Codex, user.join(".codex")),
                (Tool::Gemini, "work".to_owned(), gemini),
            ]
        );
    }

    /// `~/.config/claude` linked to `~/.claude`, or only its logs.
    #[cfg(unix)]
    #[test]
    fn a_folder_reached_two_ways_is_read_once() {
        use std::os::unix::fs::symlink;
        for whole in [true, false] {
            let user = tempfile::tempdir().expect("tempdir");
            let (one, two) = (
                user.path().join(".claude"),
                user.path().join(".config/claude"),
            );
            std::fs::create_dir_all(one.join("projects")).expect("mkdir");
            std::fs::create_dir_all(two.parent().expect("a folder")).expect("mkdir");
            if whole {
                symlink(&one, &two).expect("link");
            } else {
                std::fs::create_dir(&two).expect("mkdir");
                symlink(one.join("projects"), two.join("projects")).expect("link");
            }
            let found = homes(None, &|_| None, Some(user.path()));
            let dirs: Vec<_> = found.iter().map(|h| h.dir.clone()).collect();
            assert_eq!(dirs, [one], "whole: {whole}");
        }
    }

    #[test]
    fn any_text_is_read_without_a_panic() {
        let next = json!({ "type": "continued-in", "continuedInSessionId": A });
        let rows = log(&[
            user("2026-11-04T10:00:00Z", "x"),
            next,
            session(),
            meta(json!("cli")),
        ]);
        for tool in 0..3 {
            for text in [
                "",
                "\n\n",
                "{}",
                "[]",
                "{\"$set\":{\"$set\":{}}}",
                rows.as_str(),
            ] {
                fuzz(tool, text);
            }
        }
    }
}
