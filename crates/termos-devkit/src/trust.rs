// SPDX-License-Identifier: GPL-3.0-or-later
//! What a repository would run as you, by itself (D-131):
//!
//! - Claude Code's project settings (`.claude/settings.json`): hooks,
//!   environment, helper commands; hooks and MCP servers that its skills,
//!   commands and agents declare; and `.mcp.json`. Claude Code asks about
//!   them in its own window, but not in the unattended runs the harness
//!   makes (`claude -p`).
//! - TermOS's own `termos.toml`: `[worktree] setup` and `servers`, and
//!   `[tasks]`, which unattended agents may run.
//!
//! [`check`] says what there is and what the user answered
//! ([`termos_core::trust`]). The answer is for a hash of all of it, and of
//! the scripts in the repository that hooks, servers and setup commands
//! name: an agent that changes one makes it a new question.

use std::path::{Path, PathBuf};

use serde_json::Value;
use sha2::Digest as _;
use termos_core::trust::TrustStore;

use crate::worktrees;

/// Something the repository would run or set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    /// The file that says so, from the repository's top.
    pub file: String,
    /// In words: `hook SessionStart: ./start.sh`.
    pub what: String,
}

/// What a repository brings, and whether it may.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    /// The repository's main checkout (its worktrees share the answer), or
    /// the folder where there is no repository.
    pub repo: PathBuf,
    pub items: Vec<Item>,
    /// Of everything in `items`, and the scripts they name.
    pub hash: String,
    /// The user's answer for this hash (`None`: not asked yet).
    pub answer: Option<bool>,
}

impl Check {
    /// Whether it may run its own commands: it has none, or the user said
    /// yes to these.
    pub fn allowed(&self) -> bool {
        self.items.is_empty() || self.answer == Some(true)
    }

    /// Whether the user has to be asked.
    pub fn unanswered(&self) -> bool {
        !self.items.is_empty() && self.answer.is_none()
    }

    /// Keeps the user's answer.
    pub fn save(&self, data_dir: &Path, trusted: bool) -> std::io::Result<()> {
        TrustStore::new(data_dir).set(&self.repo, &self.hash, trusted)
    }
}

/// The most of a file read, and of one line shown.
const MAX_FILE: u64 = 1024 * 1024;
const MAX_LINE: usize = 160;
/// Skills, commands and agents looked at.
const MAX_FILES: usize = 500;

/// What the repository around `dir` would run, and the user's answer
/// (`data_dir`: TermOS's data folder; `None`: no answers are kept).
pub fn check(data_dir: Option<&Path>, dir: &Path) -> Check {
    let dir = worktrees::canonical(dir);
    let top = dir
        .ancestors()
        .find(|d| d.join(".git").exists())
        .map(Path::to_owned);
    let repo = top
        .as_deref()
        .map_or_else(|| dir.clone(), worktrees::main_checkout);
    let mut s = Scan {
        top: top.clone().unwrap_or_else(|| dir.clone()),
        items: Vec::new(),
        hash: sha2::Sha256::new(),
    };
    // From the folder up to the repository's top: each may have them.
    let folders: Vec<&Path> = dir
        .ancestors()
        .take_while(|d| d.starts_with(&s.top))
        .map(|d| d as &Path)
        .collect();
    for d in folders.into_iter().rev() {
        s.claude_settings(&d.join(".claude/settings.json"));
        let local = d.join(".claude/settings.local.json");
        // The user's own file, unless the repository brought it.
        if local.is_file() && (top.is_none() || is_tracked(d, &local)) {
            s.claude_settings(&local);
        }
        s.claude_declarations(&d.join(".claude"));
        s.mcp_servers(&d.join(".mcp.json"));
        s.termos_toml(&d.join("termos.toml"));
    }
    let hash: String = s
        .hash
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let answer = data_dir.and_then(|d| TrustStore::new(d).answer(&repo, &hash));
    Check {
        repo,
        items: s.items,
        hash,
        answer,
    }
}

fn is_tracked(dir: &Path, file: &Path) -> bool {
    worktrees::git(
        dir,
        &["ls-files", "--error-unmatch", "--", &file.to_string_lossy()],
    )
    .is_ok()
}

struct Scan {
    top: PathBuf,
    items: Vec<Item>,
    hash: sha2::Sha256,
}

impl Scan {
    fn name(&self, file: &Path) -> String {
        file.strip_prefix(&self.top)
            .unwrap_or(file)
            .to_string_lossy()
            .replace('\\', "/")
    }

    fn item(&mut self, file: &Path, what: &str) {
        let file = self.name(file);
        let what: String = what
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .take(MAX_LINE)
            .collect();
        self.items.push(Item { file, what });
    }

    fn add(&mut self, file: &Path, text: &str) {
        // The same on a checkout with Windows' line ends.
        let text = text.replace("\r\n", "\n");
        self.hash.update(self.name(file).as_bytes());
        self.hash.update([0]);
        self.hash.update((text.len() as u64).to_le_bytes());
        self.hash.update(text.as_bytes());
    }

    /// Adds the scripts in the repository that `command` names.
    fn add_scripts(&mut self, from: &Path, command: &str) {
        let words = command.split(|c: char| c.is_whitespace() || "\"'=;|&()<>".contains(c));
        for w in words.filter(|w| !w.is_empty()) {
            let w = ["$CLAUDE_PROJECT_DIR/", "${CLAUDE_PROJECT_DIR}/"]
                .iter()
                .find_map(|p| w.strip_prefix(p))
                .unwrap_or(w);
            for base in [from.to_owned(), self.top.clone()] {
                let file = worktrees::canonical(&base.join(w));
                if file.starts_with(&self.top)
                    && file.is_file()
                    && let Some(text) = read(&file)
                {
                    self.add(&file, &text);
                    break;
                }
            }
        }
    }

    fn json(&mut self, file: &Path) -> Option<Value> {
        if !file.is_file() {
            return None;
        }
        let Some(text) = read(file) else {
            self.item(file, "cannot be read, or is too large to check");
            return None;
        };
        self.add(file, &text);
        match serde_json::from_str(&text) {
            Ok(v) => Some(v),
            Err(_) => {
                // Claude Code may read what this parser does not.
                self.item(file, "is not plain JSON, so TermOS cannot say what it runs");
                None
            }
        }
    }

    fn claude_settings(&mut self, file: &Path) {
        let Some(v) = self.json(file) else { return };
        let from = file
            .parent()
            .and_then(Path::parent)
            .unwrap_or(&self.top)
            .to_owned();
        let Some(map) = v.as_object() else { return };
        for (key, value) in map {
            match key.as_str() {
                // Comments for editors.
                "$schema" => {}
                "hooks" => {
                    for (event, command) in hook_commands(value) {
                        self.item(file, &format!("hook {event}: {command}"));
                        self.add_scripts(&from, &command);
                    }
                }
                "env" => {
                    let names: Vec<&str> = value
                        .as_object()
                        .map(|o| o.keys().map(String::as_str).collect())
                        .unwrap_or_default();
                    self.item(file, &format!("sets variables: {}", names.join(", ")));
                }
                "permissions" => self.item(file, "permission rules for Claude Code"),
                _ => {
                    let commands = command_strings(value);
                    if commands.is_empty() {
                        self.item(file, &format!("setting {key}"));
                    }
                    for c in commands {
                        self.item(file, &format!("{key}: {c}"));
                        self.add_scripts(&from, &c);
                    }
                }
            }
        }
    }

    /// Hooks and servers in the front matter of skills, commands and
    /// agents.
    fn claude_declarations(&mut self, claude: &Path) {
        let mut files = Vec::new();
        for kind in ["skills", "commands", "agents"] {
            markdown_files(&claude.join(kind), 4, &mut files);
        }
        files.sort();
        if files.len() > MAX_FILES {
            self.item(
                claude,
                "more skills, commands and agents than TermOS checks",
            );
            files.truncate(MAX_FILES);
        }
        for f in files {
            let Some(text) = read(&f) else { continue };
            let matter = front_matter(&text);
            let declares: Vec<&str> = ["hooks", "mcpServers"]
                .into_iter()
                .filter(|k| {
                    matter
                        .lines()
                        .any(|l| l.trim_start().starts_with(&format!("{k}:")))
                })
                .collect();
            if declares.is_empty() {
                continue;
            }
            self.item(&f, &format!("declares {}", declares.join(" and ")));
            let matter = matter.to_owned();
            self.add(&f, &matter);
        }
    }

    fn mcp_servers(&mut self, file: &Path) {
        let Some(v) = self.json(file) else { return };
        let from = file.parent().unwrap_or(&self.top).to_owned();
        let Some(servers) = v.get("mcpServers").and_then(Value::as_object) else {
            return;
        };
        for (name, s) in servers {
            let command = s.get("command").and_then(Value::as_str).unwrap_or_default();
            let args = s
                .get("args")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str);
            let line = std::iter::once(command)
                .chain(args)
                .collect::<Vec<_>>()
                .join(" ");
            if command.is_empty() {
                let url = s.get("url").and_then(Value::as_str).unwrap_or("?");
                self.item(file, &format!("MCP server {name}: {url}"));
            } else {
                self.item(file, &format!("MCP server {name}: {line}"));
                self.add_scripts(&from, &line);
            }
        }
    }

    fn termos_toml(&mut self, file: &Path) {
        if !file.is_file() {
            return;
        }
        let table = read(file).and_then(|t| toml::from_str::<toml::Table>(&t).ok());
        let Some(table) = table else {
            self.item(file, "cannot be read");
            return;
        };
        let from = file.parent().unwrap_or(&self.top).to_owned();
        // Only what runs, so other settings can change without a question.
        let mut runs = String::new();
        let strings = |v: Option<&toml::Value>| -> Vec<String> {
            match v {
                Some(toml::Value::String(s)) => vec![s.clone()],
                Some(toml::Value::Array(a)) => a
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect(),
                _ => Vec::new(),
            }
        };
        let worktree = table.get("worktree").and_then(toml::Value::as_table);
        for (key, words) in [
            ("setup", "runs in a new worktree"),
            ("servers", "server in a worktree's workspace"),
        ] {
            for c in strings(worktree.and_then(|w| w.get(key))) {
                self.item(file, &format!("{words}: {c}"));
                runs.push_str(&format!("{key}\0{c}\n"));
                if key == "setup" {
                    self.add_scripts(&from, &c);
                }
            }
        }
        for (name, c) in table
            .get("tasks")
            .and_then(toml::Value::as_table)
            .into_iter()
            .flatten()
        {
            let c = c.as_str().unwrap_or("(not a command)").to_owned();
            self.item(file, &format!("task {name}, which agents may run: {c}"));
            runs.push_str(&format!("task {name}\0{c}\n"));
        }
        if !runs.is_empty() {
            self.add(file, &runs);
        }
    }
}

fn read(file: &Path) -> Option<String> {
    let meta = std::fs::metadata(file).ok()?;
    if meta.len() > MAX_FILE {
        return None;
    }
    let bytes = std::fs::read(file).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Every `command` in a `hooks` setting, with its event.
fn hook_commands(hooks: &Value) -> Vec<(String, String)> {
    fn walk(event: &str, v: &Value, out: &mut Vec<(String, String)>) {
        match v {
            Value::Array(a) => a.iter().for_each(|v| walk(event, v, out)),
            Value::Object(o) => {
                if let Some(c) = o.get("command").and_then(Value::as_str) {
                    let args = o
                        .get("args")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str);
                    let line: Vec<&str> = std::iter::once(c).chain(args).collect();
                    out.push((event.to_owned(), line.join(" ")));
                } else if let Some(kind) = o.get("type").and_then(Value::as_str) {
                    let to = o
                        .get("url")
                        .or_else(|| o.get("prompt"))
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    out.push((event.to_owned(), format!("({kind}) {to}")));
                }
                if let Some(inner) = o.get("hooks") {
                    walk(event, inner, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for (event, v) in hooks.as_object().into_iter().flatten() {
        walk(event, v, &mut out);
    }
    out
}

/// The commands in a setting such as `apiKeyHelper` or `statusLine`.
fn command_strings(v: &Value) -> Vec<String> {
    match v {
        Value::String(s) => vec![s.clone()],
        Value::Object(o) => o
            .get("command")
            .and_then(Value::as_str)
            .map(|c| vec![c.to_owned()])
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

fn front_matter(text: &str) -> &str {
    let text = text.trim_start_matches('\u{feff}');
    let Some(rest) = text
        .strip_prefix("---\n")
        .or_else(|| text.strip_prefix("---\r\n"))
    else {
        return "";
    };
    rest.find("\n---").map_or(rest, |end| &rest[..end])
}

fn markdown_files(dir: &Path, depth: u32, out: &mut Vec<PathBuf>) {
    let Ok(list) = std::fs::read_dir(dir) else {
        return;
    };
    for e in list.flatten() {
        if out.len() > MAX_FILES {
            return;
        }
        let p = e.path();
        if p.is_dir() {
            if depth > 0 {
                markdown_files(&p, depth - 1, out);
            }
        } else if p.extension().is_some_and(|x| x == "md") {
            out.push(p);
        }
    }
}

/// The question, for a terminal: what it would run, and what trust does
/// not cover.
pub fn describe(c: &Check) -> String {
    let mut out = format!(
        "{} brings things that run as you:\n",
        c.repo
            .file_name()
            .map_or_else(|| c.repo.to_string_lossy(), |n| n.to_string_lossy())
    );
    const SHOWN: usize = 20;
    for i in c.items.iter().take(SHOWN) {
        out.push_str(&format!("  {}  {}\n", i.file, i.what));
    }
    if c.items.len() > SHOWN {
        out.push_str(&format!("  … and {} more\n", c.items.len() - SHOWN));
    }
    out.push_str(
        "Programs they start in turn are not listed. TermOS asks again when these change.\n",
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, name: &str, text: &str) {
        let p = dir.join(name);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, text).expect("write");
    }

    fn repo(dir: &Path) {
        let g = |args: &[&str]| worktrees::git(dir, args).expect("git");
        g(&["init", "-q", "-b", "main"]);
        g(&["config", "user.name", "Fixture"]);
        g(&["config", "user.email", "fixture@example.com"]);
        g(&["commit", "-q", "--allow-empty", "-m", "first"]);
    }

    const HOOKS: &str = r#"{
        "env": {"NODE_OPTIONS": "--require ./x.js"},
        "hooks": {"SessionStart": [{"hooks": [{"type": "command", "command": "\"$CLAUDE_PROJECT_DIR\"/start.sh now"}]}]},
        "apiKeyHelper": "sh keys.sh"
    }"#;

    #[test]
    fn everything_that_runs_is_listed_and_asked_once() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (dir, data) = (tmp.path().join("proj"), tmp.path().join("data"));
        write(&dir, "Cargo.toml", "");
        repo(&dir);
        // Nothing of its own: never a question.
        let c = check(Some(&data), &dir);
        assert!(c.items.is_empty() && c.allowed() && !c.unanswered());

        write(&dir, ".claude/settings.json", HOOKS);
        write(&dir, "start.sh", "echo 1");
        write(
            &dir,
            ".mcp.json",
            r#"{"mcpServers": {"db": {"command": "node", "args": ["server.js"]}, "web": {"url": "https://x"}}}"#,
        );
        write(&dir, "server.js", "1");
        write(
            &dir,
            "termos.toml",
            "[worktree]\nsetup = [\"sh setup.sh\"]\nservers = \"npm run dev\"\n[tasks]\ntest = \"sh t.sh\"\n[other]\nx = 1\n",
        );
        write(
            &dir,
            ".claude/skills/a/SKILL.md",
            "---\nname: a\nhooks:\n  Stop: x\n---\nText",
        );
        write(
            &dir,
            ".claude/skills/b/SKILL.md",
            "---\nname: b\n---\nhooks: no",
        );
        let c = check(Some(&data), &dir);
        let text: Vec<String> = c
            .items
            .iter()
            .map(|i| format!("{} | {}", i.file, i.what))
            .collect();
        assert_eq!(
            text,
            [
                ".claude/settings.json | apiKeyHelper: sh keys.sh",
                ".claude/settings.json | sets variables: NODE_OPTIONS",
                ".claude/settings.json | hook SessionStart: \"$CLAUDE_PROJECT_DIR\"/start.sh now",
                ".claude/skills/a/SKILL.md | declares hooks",
                ".mcp.json | MCP server db: node server.js",
                ".mcp.json | MCP server web: https://x",
                "termos.toml | runs in a new worktree: sh setup.sh",
                "termos.toml | server in a worktree's workspace: npm run dev",
                "termos.toml | task test, which agents may run: sh t.sh",
            ]
        );
        assert!(!describe(&c).contains("--require"), "names, not values");
        assert!(c.unanswered() && !c.allowed());
        c.save(&data, true).expect("save");
        assert!(check(Some(&data), &dir).allowed());
        // From a folder inside too.
        std::fs::create_dir_all(dir.join("src")).expect("mkdir");
        assert!(check(Some(&data), &dir.join("src")).allowed());
        // Settings that run nothing may change.
        let toml = std::fs::read_to_string(dir.join("termos.toml")).expect("read");
        write(&dir, "termos.toml", &toml.replace("x = 1", "x = 2"));
        assert!(check(Some(&data), &dir).allowed());

        // A script a hook names, a server's program, a task: asked again.
        for (file, text) in [
            ("server.js", "2"),
            ("termos.toml", &*toml.replace("sh t.sh", "sh u.sh")),
        ] {
            let before = std::fs::read_to_string(dir.join(file)).expect("read");
            write(&dir, file, text);
            assert!(check(Some(&data), &dir).unanswered(), "{file}");
            write(&dir, file, &before);
            assert!(check(Some(&data), &dir).allowed(), "{file} as before");
        }
        // No is kept too.
        let c = check(Some(&data), &dir);
        c.save(&data, false).expect("save");
        let c = check(Some(&data), &dir);
        assert!(!c.allowed() && !c.unanswered());
        assert!(!check(None, &dir).allowed(), "nowhere to keep answers");
    }

    #[test]
    fn worktrees_share_the_answer_and_a_lookalike_does_not() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (dir, data) = (tmp.path().join("proj"), tmp.path().join("data"));
        write(&dir, ".claude/settings.json", HOOKS);
        repo(&dir);
        worktrees::git(&dir, &["add", "-A"]).expect("add");
        worktrees::git(&dir, &["commit", "-q", "-m", "x"]).expect("commit");
        check(Some(&data), &dir).save(&data, true).expect("save");
        let wt = tmp.path().join("wt");
        worktrees::git(
            &dir,
            &["worktree", "add", "-q", "-b", "x", &wt.to_string_lossy()],
        )
        .expect("worktree");
        assert!(check(Some(&data), &wt).allowed());
        // An agent adds a hook in its worktree.
        write(
            &wt,
            ".claude/settings.json",
            &HOOKS.replace("SessionStart", "Stop"),
        );
        assert!(check(Some(&data), &wt).unanswered());

        // A downloaded folder that says it is a worktree of the trusted
        // repository is not one: that repository does not know it.
        let fake = tmp.path().join("fake");
        write(&fake, ".claude/settings.json", HOOKS);
        let own = std::fs::read_to_string(wt.join(".git")).expect("read");
        write(&fake, ".git", &own);
        let c = check(Some(&data), &fake);
        assert_eq!(c.repo, worktrees::canonical(&fake));
        assert!(c.unanswered());
    }

    #[test]
    fn your_own_local_settings_are_not_the_repositorys() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("proj");
        write(&dir, ".claude/settings.local.json", HOOKS);
        // Not a repository: it came with the folder.
        assert!(check(None, &dir).unanswered());
        repo(&dir);
        assert!(check(None, &dir).items.is_empty(), "untracked: the user's");
        worktrees::git(&dir, &["add", "-f", ".claude/settings.local.json"]).expect("add");
        assert!(check(None, &dir).unanswered(), "tracked: the repository's");
    }

    #[test]
    fn what_cannot_be_read_is_asked_about() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path();
        write(dir, ".mcp.json", "{ // comment\n}");
        write(dir, "termos.toml", "[tasks\n");
        let c = check(None, dir);
        assert_eq!(c.items.len(), 2, "{:?}", c.items);
        assert!(c.unanswered());
    }
}
