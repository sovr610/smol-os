// SPDX-License-Identifier: GPL-3.0-or-later
//! What an agent CLI's folder has that runs later, outside of any sandbox: its
//! hooks, servers, skills and rules (D-166).
//!
//! In the sandbox the CLI needs that folder, for its sign-in and its
//! conversations. What it runs or follows is read-only there ([`Code::kept`]),
//! and also compared when the window has ended ([`Record`]): a file that a
//! program outside saves anew meanwhile, by renaming, is no longer covered by
//! what was mounted on the old one. Of a file that has settings and answers in
//! one, only what counts is compared ([`Part`]).
//!
//! A record is kept on disk, so that a TermOS that is killed can look when it
//! starts again. It has hashes, and nothing of what is in the files. TermOS
//! puts nothing back: the user may have done it.
//!
//! What did change stays written down until the user says that it is right
//! ([`right`]) or it is again what it was. Till then the harness, which nobody
//! watches, starts that CLI in the sandbox only ([`changed`]).

use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use termos_ai::policy::{canonical, expand_home};
use termos_ai::sandbox::around;
use termos_core::paths::{Paths, ensure_private_dir};
use termos_devkit::accounts::{claude_named, is_script};
use termos_devkit::cli_agents::Tool;

use crate::claude_box;

/// What of a file or folder counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Part {
    /// All of it.
    Whole,
    /// Of Claude Code's `.claude.json`: the servers it starts, its variables,
    /// and what the user allowed in other folders.
    ClaudeState,
    /// Of Codex's `config.toml`: all but how it looks, its model and the
    /// trust in the folder of this window.
    CodexSettings,
    /// Of Gemini CLI's `settings.json`: the same.
    GeminiSettings,
    /// Of Gemini CLI's `trustedFolders.json`: all but this folder.
    GeminiTrust,
}

impl Part {
    const ALL: [(Self, &'static str); 5] = [
        (Self::Whole, "whole"),
        (Self::ClaudeState, "claude-state"),
        (Self::CodexSettings, "codex-settings"),
        (Self::GeminiSettings, "gemini-settings"),
        (Self::GeminiTrust, "gemini-trust"),
    ];

    fn word(self) -> &'static str {
        let mut all = Self::ALL.iter();
        all.find(|(p, _)| *p == self).map_or("whole", |(_, w)| w)
    }

    /// One from a newer TermOS counts as a whole.
    fn from_word(w: &str) -> Self {
        let mut all = Self::ALL.iter();
        all.find(|(_, n)| *n == w).map_or(Self::Whole, |(p, _)| *p)
    }

    /// What counts in `text`; `None`: it cannot be read, so all of it does.
    /// `here`: the folder of the window.
    fn of(self, text: &str, here: &str) -> Option<Value> {
        let json = || serde_json::from_str::<Value>(text).ok();
        match self {
            Self::Whole => None,
            Self::ClaudeState => {
                const TRUST: [&str; 5] = [
                    "allowedTools",
                    "hasTrustDialogAccepted",
                    "hasClaudeMdExternalIncludesApproved",
                    "enabledMcpjsonServers",
                    "enableAllProjectMcpServers",
                ];
                let v = json()?;
                let mut out = serde_json::Map::new();
                let mut take = |at: &str, from: &Value, keys: &[&str]| {
                    for k in keys {
                        // Claude Code writes the empty ones by itself.
                        let some = |v: &&Value| !is_empty(v) && **v != Value::Bool(false);
                        if let Some(v) = from.get(k).filter(some) {
                            out.insert(format!("{at} {k}"), v.clone());
                        }
                    }
                };
                take("", &v, &["mcpServers", "env", "apiKeyHelper"]);
                let projects = v.get("projects").and_then(Value::as_object);
                for (dir, p) in projects.into_iter().flatten() {
                    take(dir, p, &["mcpServers"]);
                    if dir != here {
                        take(dir, p, &TRUST);
                    }
                }
                Some(Value::Object(out))
            }
            Self::CodexSettings => {
                let mut v: Value = toml::from_str(text).ok()?;
                let all = v.as_object_mut()?;
                for known in [
                    "model",
                    "model_reasoning_effort",
                    "personality",
                    "service_tier",
                    "tui",
                    "notice",
                ] {
                    all.remove(known);
                }
                drop_entry(all, "projects", here);
                Some(v)
            }
            Self::GeminiSettings => {
                let mut v = json()?;
                let all = v.as_object_mut()?;
                all.remove("ui");
                all.remove("model");
                drop_entry(all, "security", "auth");
                Some(v)
            }
            Self::GeminiTrust => {
                let mut v = json()?;
                let all = v.as_object_mut()?;
                // `TRUST_PARENT` trusts more than this folder.
                if all.get(here).is_some_and(|t| t != "TRUST_PARENT") {
                    all.remove(here);
                }
                Some(v)
            }
        }
    }
}

/// Removes `key` from the table `table`, and that one when it was all.
fn drop_entry(all: &mut serde_json::Map<String, Value>, table: &str, key: &str) {
    if let Some(Value::Object(t)) = all.get_mut(table) {
        t.remove(key);
        if t.is_empty() {
            all.remove(table);
        }
    }
}

/// What a CLI's folder has that is run or followed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Code {
    /// Read-only in the sandbox: what is there of it.
    pub kept: Vec<PathBuf>,
    /// Compared afterwards, what is not there yet too.
    pub compared: Vec<(PathBuf, Part)>,
}

/// Codex's, but for its settings, in which it also writes the user's answers.
const CODEX: &[&str] = &[
    "hooks.json",
    "AGENTS.md",
    "AGENTS.override.md",
    ".env",
    "rules",
    "skills",
    "plugins",
    "prompts",
    "agents",
    // Codex itself, as its own installer puts it there.
    "packages",
];

/// Gemini CLI's; Antigravity CLI shares its folder.
const GEMINI: &[&str] = &[
    "GEMINI.md",
    ".env",
    "extensions",
    "commands",
    "skills",
    "agents",
    "policies",
    // Programs that it has downloaded.
    "tmp/bin",
];

/// What the CLIs that are at work outside keep in their folder: scripts that
/// they run before their commands, and of Codex the very program that holds
/// its commands (`tmp/arg0-linux/…/codex-linux-sandbox`). One in the sandbox
/// gets folders of its own there.
pub fn at_work(tool: Tool) -> &'static [&'static str] {
    match tool {
        Tool::Claude => claude_box::AT_WORK,
        Tool::Codex => &["tmp", "shell_snapshots", "app-server-daemon"],
        Tool::Gemini | Tool::Antigravity => &[],
    }
}

/// The folders of these in which the CLIs write rules by themselves: made
/// before the window starts, as nothing can be mounted where nothing is.
fn made_first(tool: Tool) -> Option<&'static str> {
    match tool {
        Tool::Codex => Some("rules"),
        Tool::Gemini | Tool::Antigravity => Some("policies"),
        Tool::Claude => None,
    }
}

/// Where a CLI's code is looked for.
#[derive(Debug, Clone, Copy)]
pub struct Where<'a> {
    /// The folder of its settings, as the kernel names it.
    pub own: &'a Path,
    /// Claude Code's `.claude.json`.
    pub state: Option<&'a Path>,
    pub home: Option<&'a Path>,
    /// Where the window starts, and writes.
    pub here: &'a Path,
}

/// The code of `tool`.
pub fn of(tool: Tool, at: Where<'_>) -> Code {
    let own = at.own;
    if let Some(name) = made_first(tool).filter(|_| own.is_dir()) {
        let dir = own.join(name);
        if !dir.exists()
            && let Err(e) = std::fs::create_dir(&dir)
        {
            tracing::warn!("{} cannot be made: {e}", dir.display());
        }
    }
    let named = |names: &[&str]| -> Vec<PathBuf> { names.iter().map(|n| own.join(n)).collect() };
    // Those that the CLI has to write, and what in them counts.
    let mut open: Vec<(PathBuf, Part)> = Vec::new();
    let mut known = match tool {
        Tool::Claude => {
            open.extend(at.state.map(|f| (f.to_owned(), Part::ClaudeState)));
            named(claude_box::CODE)
        }
        Tool::Codex => {
            open.push((own.join("config.toml"), Part::CodexSettings));
            // One for each `--profile`.
            let beside = std::fs::read_dir(own).into_iter().flatten().flatten();
            let profiles = beside.map(|e| e.path()).filter(|p| {
                let name = p.file_name().and_then(|n| n.to_str());
                name.is_some_and(|n| n.ends_with(".config.toml"))
            });
            open.extend(profiles.map(|p| (p, Part::CodexSettings)));
            named(CODEX)
        }
        Tool::Gemini | Tool::Antigravity => {
            open.push((own.join("settings.json"), Part::GeminiSettings));
            open.push((own.join("trustedFolders.json"), Part::GeminiTrust));
            named(GEMINI)
        }
    };
    if tool == Tool::Antigravity {
        // Its own are beside those. What else it runs is not known.
        let its = named(&["config/mcp_config.json", "config/hooks.json"]);
        open.extend(its.into_iter().map(|p| (p, Part::Whole)));
    }
    let mut there: BTreeSet<PathBuf> = known.iter().filter(|p| p.exists()).cloned().collect();
    if tool == Tool::Claude {
        there.extend(claude_box::code_in(own));
    }
    there.extend(claude_named(own));
    let settings = open.iter().map(|(p, _)| p).chain(&known);
    let settings = settings.filter(|p| p.is_file());
    there.extend(settings.flat_map(|p| named_in(p, own, at.home)));
    // What the CLI writes stays writable, whoever names it.
    there.retain(|p| !open.iter().any(|(o, _)| o == p));
    let kept = claude_box::with_links(there, own, Some(at.here));
    known.extend(kept.iter().cloned());
    known.sort();
    known.dedup();
    Code {
        kept,
        compared: known
            .into_iter()
            .map(|p| (p, Part::Whole))
            .chain(open)
            .collect(),
    }
}

/// The scripts in the folder `own` that the commands in the settings `file`
/// name: `python3 ~/.codex/notify.py`. One in a folder of its own counts with
/// that, for what it loads from there.
fn named_in(file: &Path, own: &Path, home: Option<&Path>) -> Vec<PathBuf> {
    fn commands<'a>(v: &'a Value, is_command: bool, out: &mut Vec<&'a str>) {
        match v {
            Value::String(s) if is_command => out.push(s),
            Value::Array(all) => all.iter().for_each(|v| commands(v, is_command, out)),
            Value::Object(all) => {
                for (k, v) in all {
                    let named = ["command", "args", "notify"].contains(&k.as_str())
                        || k.ends_with("Command")
                        || k.ends_with("Helper");
                    commands(v, is_command || named, out);
                }
            }
            _ => {}
        }
    }
    let text = std::fs::read_to_string(file).unwrap_or_default();
    let v: Option<Value> = if file.extension().is_some_and(|x| x == "toml") {
        toml::from_str(&text).ok()
    } else {
        serde_json::from_str(&text).ok()
    };
    let mut all = Vec::new();
    if let Some(v) = &v {
        commands(v, false, &mut all);
    }
    let words = all
        .iter()
        .flat_map(|c| c.split(|c: char| c.is_whitespace() || "\"'`=;&|()<>".contains(c)));
    let mut out = Vec::new();
    for w in words.filter(|w| !w.is_empty()) {
        let w = ["$HOME/", "${HOME}/"]
            .iter()
            .find_map(|h| w.strip_prefix(h))
            .map_or_else(|| PathBuf::from(w), |rest| Path::new("~").join(rest));
        let at = around::target(&expand_home(&w, home));
        if !at.starts_with(own) || !at.is_file() || !is_script(&at) {
            continue;
        }
        let is_text = at.extension().is_some_and(|x| x == "md");
        out.push(match at.parent() {
            Some(dir) if dir != own && !is_text => dir.to_owned(),
            _ => at,
        });
    }
    out
}

/// The files of one window and what they were when it started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    /// Its name to the user: Codex CLI.
    pub cli: String,
    /// The folder of its settings.
    pub folder: PathBuf,
    /// Where the window was started.
    pub here: PathBuf,
    /// The process that holds the window's gate, and when it began.
    pub process: (u32, Option<u64>),
    /// Its endpoint: only programs in this sandbox have it.
    pub gate: Option<PathBuf>,
    /// Nothing is read-only there, so a folder counts with what is in it.
    pub deep: bool,
    /// The program has ended, and these changed: the user was told.
    pub told: bool,
    pub files: Vec<(PathBuf, Part, String)>,
}

impl Record {
    /// Looks at the files now.
    pub fn looks(&mut self, compared: &[(PathBuf, Part)]) {
        let was = |(p, part): &(PathBuf, Part)| (p.clone(), *part, self.is(p, *part));
        self.files = compared.iter().map(was).collect();
    }

    fn is(&self, p: &Path, part: Part) -> String {
        looks_like(p, part, &self.here.to_string_lossy(), self.deep)
    }

    /// The names of those that are something else now.
    pub fn changed(&self) -> Vec<String> {
        let now = self.files.iter().filter(|f| self.is_other(f));
        now.map(|(p, ..)| {
            let short = p.strip_prefix(&self.folder).ok();
            let short = short.or(p.file_name().map(Path::new)).unwrap_or(p);
            format!("`{}`", short.display())
        })
        .collect()
    }

    fn is_other(&self, (p, part, was): &(PathBuf, Part, String)) -> bool {
        self.is(p, *part) != *was
    }

    /// What to tell the user, if anything of it changed.
    pub fn compare(&self) -> Option<String> {
        let changed = self.changed();
        if changed.is_empty() {
            return None;
        }
        let (cli, folder) = (&self.cli, self.folder.display());
        Some(format!(
            "Changed while {cli} was in the sandbox: {} in {folder}. These say what it starts, allows or follows: if it was not you, look there before you start {cli} outside the sandbox. If all is right, `termos agent changed --ok` says so.",
            changed.join(", ")
        ))
    }

    fn read(file: &Path) -> Option<Self> {
        Self::from_text(&std::fs::read_to_string(file).ok()?)
    }

    /// Writes it to `file`, never half of it, for the user alone.
    pub fn save(&self, file: &Path) -> io::Result<()> {
        use std::io::Write as _;
        let dir = file.parent().unwrap_or(file);
        ensure_private_dir(dir)?;
        let mut new = tempfile::NamedTempFile::new_in(dir)?;
        new.write_all(self.to_text().as_bytes())?;
        new.persist(file)?;
        Ok(())
    }

    /// The program has ended: what to tell the user, if anything changed. That
    /// stays written down in `dir` ([`records`]).
    pub fn over(self, dir: &Path) -> Option<String> {
        let news = self.compare()?;
        if let Err(e) = self.keep(dir) {
            tracing::warn!("{news} (this could not be written down: {e})");
        }
        Some(news)
    }

    fn keep(mut self, dir: &Path) -> io::Result<()> {
        let mut files = std::mem::take(&mut self.files);
        files.retain(|f| self.is_other(f));
        // What counts of some files is not the same in every folder.
        let here = files.iter().any(|(_, part, _)| *part != Part::Whole);
        let here = if here {
            self.here.as_path()
        } else {
            Path::new("")
        };
        let of = [&*self.folder.to_string_lossy(), &*here.to_string_lossy()];
        let name = hash(&[of[0].as_bytes(), of[1].as_bytes(), &[u8::from(self.deep)]]);
        let at = dir.join(format!("changed-{name}.json"));
        ensure_private_dir(dir)?;
        let mut how = std::fs::OpenOptions::new();
        how.create(true).write(true).truncate(false);
        // Several can end at once.
        let lock = how.open(dir.join("lock"))?;
        lock.lock()?;
        // From before the first change that nobody has looked at.
        let earlier = Self::read(&at).map(|r| r.files).unwrap_or_default();
        files.retain(|(p, ..)| !earlier.iter().any(|(e, ..)| e == p));
        files.extend(earlier);
        (self.files, self.told, self.gate) = (files, true, None);
        self.save(&at)
    }

    pub fn to_text(&self) -> String {
        let text = |p: &Path| p.to_str().map(str::to_owned);
        // A path that is no text is not in any list of ours.
        let files = self.files.iter().filter_map(|(p, part, was)| {
            Some(json!({ "path": text(p)?, "part": part.word(), "was": was }))
        });
        json!({
            "cli": self.cli,
            "folder": text(&self.folder),
            "here": text(&self.here),
            "pid": self.process.0,
            "began": self.process.1,
            "gate": self.gate.as_deref().and_then(text),
            "deep": self.deep,
            "told": self.told,
            "files": files.collect::<Vec<_>>(),
        })
        .to_string()
    }

    pub fn from_text(text: &str) -> Option<Self> {
        let v: Value = serde_json::from_str(text).ok()?;
        let path = |k: &str| v[k].as_str().map(PathBuf::from);
        let file = |f: &Value| {
            let part = Part::from_word(f["part"].as_str()?);
            Some((f["path"].as_str()?.into(), part, f["was"].as_str()?.into()))
        };
        Some(Self {
            cli: v["cli"].as_str()?.to_owned(),
            folder: path("folder")?,
            here: path("here")?,
            process: (u32::try_from(v["pid"].as_u64()?).ok()?, v["began"].as_u64()),
            gate: path("gate"),
            deep: v["deep"].as_bool()?,
            told: v["told"].as_bool().unwrap_or_default(),
            files: v["files"].as_array()?.iter().filter_map(file).collect(),
        })
    }
}

/// Where the records are: out of sight for every agent.
pub fn records(state_dir: &Path) -> PathBuf {
    state_dir.join("boxes")
}

/// All records in `dir`, with their files.
pub fn all(dir: &Path) -> Vec<(PathBuf, Record)> {
    let all = std::fs::read_dir(dir).into_iter().flatten().flatten();
    let all = all.map(|e| e.path());
    all.filter_map(|f| Record::read(&f).map(|r| (f, r)))
        .collect()
}

/// What of a CLI's `folder` changed while a program in the sandbox could write
/// there, or does so now, and nobody has said yet that it is right.
pub fn changed(state_dir: &Path, folder: &Path) -> Vec<String> {
    let folder = canonical(folder);
    let mut out: Vec<String> = all(&records(state_dir))
        .into_iter()
        .filter(|(_, r)| r.folder == folder)
        .flat_map(|(_, r)| r.changed())
        .collect();
    out.sort();
    out.dedup();
    out
}

/// What the user types when all that changed is right.
pub(crate) const SAY_SO: &str = "termos agent changed --ok";

/// Why the harness does not start a CLI outside of the sandbox whose files are
/// `changed`.
pub fn not_outside(changed: &[String]) -> String {
    format!(
        "{} in its account's folder changed while a program was in the sandbox, and would count outside. Look at it; if it is right, `{SAY_SO}` says so",
        changed.join(", ")
    )
}

/// The user has looked: what changed is right. Not what one changes that is
/// still at work.
pub fn right(paths: &Paths) -> io::Result<()> {
    for (file, r) in all(&records(&paths.state_dir)) {
        if r.told {
            std::fs::remove_file(file)?;
        }
    }
    claude_box::settings_are_right(paths)
}

/// When the process `pid` began, in the kernel's own count: a number is given
/// again. `None`: it is not there, or the system does not say.
pub fn began(pid: u32) -> Option<u64> {
    if cfg!(target_os = "macos") {
        // Its date and time, to the second.
        let mut ps = std::process::Command::new("/bin/ps");
        ps.args(["-o", "lstart=", "-p", &pid.to_string()]);
        let out = ps.env("LC_ALL", "C").env("TZ", "UTC").output().ok()?;
        let said = out.stdout.trim_ascii();
        // Some number for these words, always the same one.
        let one = |n: u64, b: &u8| n.wrapping_mul(131).wrapping_add(u64::from(*b));
        return (!said.is_empty()).then(|| said.iter().fold(7, one));
    }
    if !cfg!(target_os = "linux") {
        return None;
    }
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // After the name, which can have anything in it; the 22nd field.
    let (_, rest) = stat.rsplit_once(')')?;
    rest.split_whitespace().nth(19)?.parse().ok()
}

fn hash(parts: &[&[u8]]) -> String {
    let mut h = Sha256::new();
    for p in parts {
        // With its length: `a, bc` is not `ab, c`.
        h.update(p.len().to_le_bytes());
        h.update(p);
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// `v` with its keys in order: how a program sorts them says nothing.
fn in_order(v: &Value) -> String {
    match v {
        Value::Object(all) => {
            let mut all: Vec<_> = all.iter().collect();
            all.sort_by_key(|(k, _)| *k);
            let all = all.iter().map(|(k, v)| format!("{k:?}:{}", in_order(v)));
            format!("{{{}}}", all.collect::<Vec<_>>().join(","))
        }
        Value::Array(all) => {
            let all: Vec<String> = all.iter().map(in_order).collect();
            format!("[{}]", all.join(","))
        }
        v => v.to_string(),
    }
}

/// What is at `p`, all of it.
pub fn looks_whole(p: &Path) -> String {
    looks_like(p, Part::Whole, "", false)
}

/// What is at `p`, in a word or a hash.
fn looks_like(p: &Path, part: Part, here: &str, deep: bool) -> String {
    let Ok(m) = p.symlink_metadata() else {
        return "nothing".into();
    };
    if m.is_symlink() {
        let to = std::fs::read_link(p).unwrap_or_default();
        let to = hash(&[to.to_string_lossy().as_bytes()]);
        // And what it leads to, which the program may be able to write.
        let there = std::fs::canonicalize(p).map(|to| looks_like(&to, part, here, deep));
        return format!("link {to} {}", there.unwrap_or_else(|_| "nothing".into()));
    }
    if m.is_dir() {
        let mut parts = vec![which(&m, deep)];
        if deep {
            below(p, &mut parts);
        }
        let parts: Vec<&[u8]> = parts.iter().map(String::as_bytes).collect();
        return format!("folder {}", hash(&parts));
    }
    if !m.is_file() {
        // To open a pipe would wait for somebody at its other end.
        return format!("other {}", hash(&[which(&m, true).as_bytes()]));
    }
    // No settings are so large.
    const LARGE: u64 = 16 * 1024 * 1024;
    let read = if m.len() > LARGE {
        Err(io::ErrorKind::FileTooLarge.into())
    } else {
        std::fs::read(p)
    };
    let Ok(bytes) = read else {
        return format!("file {}", hash(&[which(&m, true).as_bytes()]));
    };
    let counts = std::str::from_utf8(&bytes).ok().and_then(|t| {
        // Nothing in it is as good as none.
        let empty = if t.trim().is_empty() { "{}" } else { t };
        let empty = if part == Part::CodexSettings {
            t
        } else {
            empty
        };
        part.of(empty, here)
    });
    match counts {
        // As when there is no file: the CLI makes it for its own answers.
        Some(v) if is_empty(&v) => "nothing".into(),
        Some(v) => format!("part {}", hash(&[in_order(&v).as_bytes()])),
        None => format!("file {}", hash(&[&bytes])),
    }
}

fn is_empty(v: &Value) -> bool {
    match v {
        Value::Object(o) => o.is_empty(),
        Value::Array(a) => a.is_empty(),
        _ => false,
    }
}

/// Which file or folder it is; `state`: also in which state. Nobody can set
/// back when that last changed.
fn which(m: &std::fs::Metadata, state: bool) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let mut out = format!("{} {} {:?}", m.dev(), m.ino(), m.created().ok());
        if state {
            out += &format!(" {} {} {}", m.len(), m.ctime(), m.ctime_nsec());
        }
        out
    }
    #[cfg(not(unix))]
    {
        let mut out = format!("{:?}", m.created().ok());
        if state {
            out += &format!(" {} {:?}", m.len(), m.modified().ok());
        }
        out
    }
}

/// Everything in `dir`, by name and state, but no more than anybody has there.
fn below(dir: &Path, out: &mut Vec<String>) {
    const MOST: usize = 20_000;
    let all = std::fs::read_dir(dir).into_iter().flatten().flatten();
    let mut all: Vec<PathBuf> = all.map(|e| e.path()).collect();
    all.sort();
    for p in all {
        if out.len() >= MOST {
            return;
        }
        let Ok(m) = p.symlink_metadata() else {
            continue;
        };
        out.push(format!("{} {}", p.display(), which(&m, true)));
        if m.is_dir() {
            below(&p, out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(p: &Path, text: &str) {
        std::fs::create_dir_all(p.parent().expect("a folder")).expect("mkdir");
        std::fs::write(p, text).expect("write");
    }

    /// A record of `tool` with its folder in `dir`.
    fn record(tool: Tool, dir: &Path, deep: bool) -> Record {
        let folder = dir.join("own");
        let mut r = Record {
            cli: tool.title().to_owned(),
            here: dir.join("proj"),
            process: (1, Some(2)),
            gate: None,
            deep,
            told: false,
            files: Vec::new(),
            folder: folder.clone(),
        };
        r.looks(&code_of(tool, &folder).compared);
        r
    }

    fn code_of(tool: Tool, own: &Path) -> Code {
        let home = own.parent().expect("a home");
        let at = Where {
            own,
            state: Some(&own.join(".claude.json")),
            home: Some(home),
            here: &home.join("proj"),
        };
        of(tool, at)
    }

    /// As the kernel names it.
    fn folder() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let top = termos_ai::policy::canonical(dir.path());
        (dir, top)
    }

    #[test]
    fn what_is_kept_is_there_and_what_is_compared_need_not_be() {
        let dir = tempfile::tempdir().expect("tempdir");
        let own = dir.path().join("own");
        for f in ["settings.json", "CLAUDE.md", "status.sh", "history.jsonl"] {
            write(&own.join(f), "{}");
        }
        std::fs::create_dir(own.join("hooks")).expect("mkdir");
        let names = |all: &[PathBuf]| -> Vec<String> {
            let name = |p: &PathBuf| p.file_name().map(|n| n.to_string_lossy().into_owned());
            all.iter().filter_map(name).collect()
        };
        let code = code_of(Tool::Claude, &own);
        let kept = ["CLAUDE.md", "hooks", "settings.json", "status.sh"];
        assert_eq!(names(&code.kept), kept);
        let all: Vec<PathBuf> = code.compared.iter().map(|(p, _)| p.clone()).collect();
        let all = names(&all);
        for n in ["skills", "settings.local.json", "status.sh", ".claude.json"] {
            assert!(all.iter().any(|a| a == n), "{n} in {all:?}");
        }
        assert!(!all.iter().any(|a| a == "history.jsonl"));
        // Codex writes its rules by itself: they are made, to be kept.
        write(&own.join("hooks.json"), "{}");
        let kept = names(&code_of(Tool::Codex, &own).kept);
        let all = ["CLAUDE.md", "hooks", "hooks.json", "rules", "status.sh"];
        assert_eq!(kept, all);
        let kept = names(&code_of(Tool::Gemini, &own).kept);
        assert!(kept.iter().any(|n| n == "policies"), "{kept:?}");
        assert!(!kept.iter().any(|n| n == "settings.json"), "{kept:?}");
        let none = code_of(Tool::Codex, &dir.path().join("none"));
        assert!(none.kept.is_empty() && !dir.path().join("none").exists());
    }

    /// Settings kept in git or by a program for them are links: what they lead
    /// to is what is run.
    #[cfg(unix)]
    #[test]
    fn what_a_link_leads_to_is_kept_and_compared() {
        use std::os::unix::fs::symlink;
        let (_dir, top) = folder();
        let (own, proj) = (top.join("own"), top.join("proj"));
        write(&own.join("dot/settings.json"), "{}");
        write(&own.join("dot/one/SKILL.md"), "a");
        write(&proj.join("CLAUDE.md"), "a");
        write(&proj.join("mine/SKILL.md"), "a");
        write(&top.join("far.sh"), "a");
        std::fs::create_dir(own.join("skills")).expect("mkdir");
        for (to, at) in [
            (PathBuf::from("dot/settings.json"), "settings.json"),
            (own.join("dot/one"), "skills/one"),
            (proj.join("mine"), "skills/mine"),
            (proj.join("CLAUDE.md"), "CLAUDE.md"),
            (top.join("far.sh"), "hooks"),
            (top.clone(), "agents"),
        ] {
            symlink(to, own.join(at)).expect("link");
        }
        let kept = code_of(Tool::Claude, &own).kept;
        for (at, is) in [
            (own.join("dot/settings.json"), true),
            (own.join("dot/one"), true),
            (proj.join("CLAUDE.md"), true),
            // The project itself is the user's to work on.
            (proj.join("mine"), false),
            // Out of its reach already, and what everything is in.
            (top.join("far.sh"), false),
            (top.clone(), false),
        ] {
            assert_eq!(kept.contains(&at), is, "{} in {kept:?}", at.display());
        }
        let r = record(Tool::Claude, &top, false);
        assert_eq!(r.compare(), None);
        write(&proj.join("CLAUDE.md"), "b");
        let said = r.compare().expect("news");
        assert!(said.contains("`CLAUDE.md`"), "{said}");

        // One that has to stay writable is looked at through the link.
        write(&proj.join("codex.toml"), "model = \"a\"\n");
        symlink(proj.join("codex.toml"), own.join("config.toml")).expect("link");
        let r = record(Tool::Codex, &top, false);
        write(&proj.join("codex.toml"), "model = \"b\"\n");
        assert_eq!(r.compare(), None);
        write(&proj.join("codex.toml"), "notify = [\"x\"]\n");
        let said = r.compare().expect("news");
        assert!(said.contains(": `config.toml` in "), "{said}");
    }

    /// Whatever its folder is called: the CLI's next start runs it outside.
    #[test]
    fn a_script_that_the_settings_name_is_kept() {
        let (_dir, top) = folder();
        let own = top.join("own");
        for f in ["notify.py", "mine/hook.sh", "mcp/a/index.js", "notes/x.md"] {
            write(&own.join(f), "x");
        }
        write(&own.join("sessions/a.jsonl"), "x");
        let settings = r#"
notify = ["python3", "~/own/mine/hook.sh"]
model_instructions_file = "~/own/sessions/a.jsonl"
[mcp_servers.a]
command = "node"
args = ["$HOME/own/mcp/a/index.js", "~/own/sessions/a.jsonl", "~/own/notes/x.md"]
"#;
        write(&own.join("config.toml"), settings);
        write(&own.join("work.config.toml"), "model = \"a\"\n");
        let code = code_of(Tool::Codex, &own);
        let kept: Vec<_> = code.kept.iter().map(|p| p.strip_prefix(&own)).collect();
        let kept: Vec<_> = kept.into_iter().flatten().collect();
        let all = ["mcp/a", "mine", "notes/x.md", "notify.py", "rules"];
        assert_eq!(kept, all.map(Path::new));
        let r = record(Tool::Codex, &top, false);
        write(&own.join("work.config.toml"), "notify = [\"x\"]\n");
        let said = r.compare().expect("news");
        assert!(said.contains(": `work.config.toml` in "), "{said}");
        // The same in JSON.
        let hooks = r#"{"hooks": {"x": [{"hooks": [{"command": "'~/own/mine/hook.sh' a"}]}]}}"#;
        write(&own.join("settings.json"), hooks);
        let kept = code_of(Tool::Gemini, &own).kept;
        assert!(kept.contains(&own.join("mine")), "{kept:?}");
    }

    #[test]
    fn the_users_model_and_trust_are_no_news() {
        let dir = tempfile::tempdir().expect("tempdir");
        let own = dir.path().join("own");
        let here = dir.path().join("proj").display().to_string();
        let quoted = |p: &str| serde_json::to_string(p).expect("text");
        let key = quoted(&here);
        // Each: the CLI, its file, what it was, what is no news, what is.
        let codex = "model = \"a\"\n[mcp_servers.x]\ncommand = \"x\"\n";
        let gemini = "{\"ui\": {\"theme\": \"a\"}, \"hooks\": {\"a\": 1, \"b\": 2}}";
        let claude = "{\"projects\": {\"/p\": {\"mcpServers\": {\"x\": {}}}}}";
        let cases = [
            (
                Tool::Codex,
                "config.toml",
                codex.to_owned(),
                format!(
                    "model = \"b\"\n[tui]\nx = 1\n[projects.{key}]\ntrust_level = \"trusted\"\n[mcp_servers.x]\ncommand = \"x\"\n"
                ),
                vec![
                    codex.replace("\"x\"\n", "\"y\"\n"),
                    format!("{codex}[projects.\"/other\"]\ntrust_level = \"trusted\"\n"),
                    format!("notify = [\"x\"]\n{codex}"),
                    "not = toml =".to_owned(),
                    String::new(),
                ],
            ),
            (
                Tool::Gemini,
                "settings.json",
                gemini.to_owned(),
                "{\"hooks\": {\"b\": 2, \"a\": 1}, \"security\": {\"auth\": {\"selectedType\": \"x\"}}}"
                    .to_owned(),
                vec![
                    "{\"hooks\": {\"a\": 1}}".to_owned(),
                    "{\"hooks\": {\"a\": 1, \"b\": 2}, \"security\": {\"auth\": {}, \"folderTrust\": {}}}"
                        .to_owned(),
                ],
            ),
            (
                Tool::Gemini,
                "trustedFolders.json",
                "{}".to_owned(),
                format!("{{{key}: \"TRUST_FOLDER\"}}"),
                vec![
                    format!("{{{key}: \"TRUST_PARENT\"}}"),
                    "{\"/other\": \"TRUST_FOLDER\"}".to_owned(),
                ],
            ),
            (
                Tool::Claude,
                ".claude.json",
                claude.to_owned(),
                format!(
                    r#"{{"numStartups": 3, "projects": {{
                        {key}: {{"hasTrustDialogAccepted": true, "allowedTools": ["Bash"]}},
                        "/p": {{"mcpServers": {{"x": {{}}}}}},
                        "/q": {{"mcpServers": {{}}, "hasTrustDialogAccepted": false}}
                    }}}}"#
                ),
                vec![
                    r#"{"mcpServers": {"y": {}}}"#.to_owned(),
                    "{}".to_owned(),
                    claude.replacen('{', r#"{"env": {"A": "b"}, "#, 1),
                    claude.replace(
                        r#""projects": {"#,
                        r#""projects": {"/q": {"hasTrustDialogAccepted": true}, "#,
                    ),
                ],
            ),
        ];
        for (tool, file, before, same, news) in cases {
            let at = own.join(file);
            write(&at, &before);
            let r = record(tool, dir.path(), false);
            write(&at, &same);
            assert_eq!(r.compare(), None, "{file}: {same}");
            for other in news {
                write(&at, &other);
                let said = r.compare().unwrap_or_else(|| panic!("{file}: {other}"));
                assert!(
                    said.contains(&format!("{} was in the sandbox: `{file}` in", tool.title())),
                    "{said}"
                );
            }
            std::fs::remove_file(&at).expect("rm");
        }
        // A file that the CLI makes for its answers is no news either.
        let r = record(Tool::Codex, dir.path(), false);
        write(&own.join("config.toml"), "model = \"b\"\n");
        assert_eq!(r.compare(), None);
    }

    #[test]
    fn a_record_has_no_text_of_the_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let own = dir.path().join("own");
        write(&own.join(".env"), "KEY=a-secret");
        write(&own.join("config.toml"), "token = \"a-secret\"\n");
        let mut r = record(Tool::Codex, dir.path(), false);
        r.gate = Some("/run/gate/1-1.sock".into());
        let text = r.to_text();
        assert!(
            !text.contains("a-secret") && text.contains("config.toml"),
            "{text}"
        );
        assert_eq!(Record::from_text(&text), Some(r));
        for bad in ["", "{}", "[]", "{\"cli\": 1}"] {
            assert_eq!(Record::from_text(bad), None);
        }
    }

    #[test]
    fn a_new_file_a_link_and_another_folder_are_news() {
        let dir = tempfile::tempdir().expect("tempdir");
        let own = dir.path().join("own");
        write(&own.join("skills/one/SKILL.md"), "a");
        let r = record(Tool::Codex, dir.path(), false);
        write(&own.join("skills/one/SKILL.md"), "b");
        assert_eq!(r.compare(), None, "it was read-only: the user did this");
        write(&own.join("AGENTS.md"), "x");
        std::fs::rename(own.join("skills"), own.join("old")).expect("mv");
        std::fs::create_dir(own.join("skills")).expect("mkdir");
        let said = r.compare().expect("news");
        assert!(said.contains(": `AGENTS.md`, `skills` in "), "{said}");

        // Where nothing is read-only, what is in a folder counts too.
        write(&own.join("skills/one/SKILL.md"), "a");
        let r = record(Tool::Codex, dir.path(), true);
        assert_eq!(r.compare(), None);
        write(&own.join("skills/one/run.sh"), "b");
        assert!(r.compare().is_some_and(|s| s.contains(": `skills` in ")));
        #[cfg(unix)]
        {
            let r = record(Tool::Codex, dir.path(), false);
            std::os::unix::fs::symlink("/x", own.join("hooks.json")).expect("link");
            assert!(r.compare().is_some_and(|s| s.contains("`hooks.json`")));
        }
    }
}
