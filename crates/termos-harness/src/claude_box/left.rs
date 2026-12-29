// SPDX-License-Identifier: GPL-3.0-or-later
//! What a run changed in the account's own files does not count for the next
//! one (D-168).
//!
//! TermOS reads there which addresses the user allowed, which proxy they go
//! through, and whether Claude Code can sign in inside the box at all. An
//! agent can change these files, though they are read-only for it
//! ([`termos_ai::sandbox::around`]): the next run would reach whatever it
//! wrote, or go without the box. Who changed a file during a run nobody can
//! tell, so TermOS passes over it until it says something else.
//!
//! Each run writes down what counted when it began, in its folder; so what it
//! left is found by other runs beside it, and also after a crash. Only hashes
//! are kept, as there can be keys in these files.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};
use termos_ai::sandbox;
use termos_ai::wall::next;
use termos_core::paths::Paths;

use super::{CLOUDS, HELPERS, ITS_TMP, SOCKET, canonical};

/// How a rule begins that allows a page.
pub(super) const PAGE: &str = "WebFetch(domain:";

/// In a run's folder.
const BEFORE: &str = "before.json";

/// What stands in `file`, if that is one that can be read.
pub(super) fn read(file: &Path) -> Value {
    // A pipe in its place would hold whoever opens it.
    let is_file = file.metadata().is_ok_and(|m| m.is_file());
    let text = is_file.then(|| std::fs::read(file).ok()).flatten();
    let v = text.and_then(|t| serde_json::from_slice(&t).ok());
    v.map_or(Value::Null, |v| counts(&v))
}

/// The part of a settings file or a `.claude.json` that TermOS goes by. It
/// sees no more of them than this, so nothing can be forgotten here.
pub(super) fn counts(v: &Value) -> Value {
    let mut out = Map::new();
    if let Some(all) = v.get("env").and_then(Value::as_object) {
        let ours = |k: &str| {
            let one = ["ANTHROPIC_BASE_URL", SOCKET, ITS_TMP].contains(&k);
            one || CLOUDS.contains(&k) || next::variables().any(|n| n == k)
        };
        let env = all.iter().filter(|(k, _)| ours(k));
        let env: Map<String, Value> = env.map(|(k, v)| (k.clone(), v.clone())).collect();
        out.insert("env".into(), env.into());
    }
    for key in HELPERS.iter().chain(&["proxyAuthHelper"]) {
        if let Some(v) = v.get(key) {
            out.insert((*key).into(), v.clone());
        }
    }
    let list = |at: &str| v.pointer(at).and_then(Value::as_array).cloned();
    let mut pages = list("/permissions/allow").unwrap_or_default();
    pages.retain(|r| r.as_str().is_some_and(|r| r.starts_with(PAGE)));
    if !pages.is_empty() {
        out.insert("permissions".into(), json!({"allow": pages}));
    }
    if let Some(all) = list("/sandbox/network/allowedDomains") {
        out.insert(
            "sandbox".into(),
            json!({"network": {"allowedDomains": all}}),
        );
    }
    if let Some(all) = servers(v) {
        out.insert("mcpServers".into(), all);
    }
    let projects = v.get("projects").and_then(Value::as_object);
    let named = projects.into_iter().flatten();
    let named = named.filter_map(|(at, p)| Some((at.clone(), json!({"mcpServers": servers(p)?}))));
    let named: Map<String, Value> = named.collect();
    out.insert("projects".into(), named.into());
    // A key without anything in it says as little as none.
    out.retain(|_, v| v.as_object().is_none_or(|o| !o.is_empty()));
    out.into()
}

/// Those of `mcpServers` that are elsewhere.
fn servers(v: &Value) -> Option<Value> {
    let all = v.get("mcpServers")?.as_object()?.iter();
    let all = all.filter_map(|(name, s)| Some((name.clone(), json!({"url": s.get("url")?}))));
    let all: Map<String, Value> = all.collect();
    (!all.is_empty()).then(|| all.into())
}

fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Of where `file` leads, when it is a link.
fn mark_of_link(file: &Path) -> Option<String> {
    let to = file.is_symlink().then(|| canonical(file))?;
    Some(hash(to.as_os_str().as_encoded_bytes()))
}

/// Of [`counts`]; nothing at all is the same as a file that is not there.
fn mark(v: &Value) -> String {
    let nothing = v.as_object().is_some_and(Map::is_empty);
    hash(
        if nothing { &Value::Null } else { v }
            .to_string()
            .as_bytes(),
    )
}

/// What is known of a file that a run changed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Known {
    /// It does not count while it says this. Of a link that a run made: while
    /// it leads there, as what is there can change with no run at work.
    left: String,
    /// What it said before the first such run.
    good: String,
}

/// Where that is kept: out of sight for every agent.
fn known_at(paths: &Paths, file: &Path) -> PathBuf {
    let name = hash(file.as_os_str().as_encoded_bytes());
    paths.state_dir.join("claude-left").join(name)
}

fn known(paths: &Paths, file: &Path) -> Option<Known> {
    let text = std::fs::read_to_string(known_at(paths, file)).ok()?;
    let (left, good) = text.trim().split_once('\n')?;
    Some(Known {
        left: left.to_owned(),
        good: good.to_owned(),
    })
}

fn keep(paths: &Paths, file: &Path, k: &Known) -> std::io::Result<()> {
    use std::io::Write as _;
    let at = known_at(paths, file);
    let dir = at.parent().unwrap_or(&at);
    termos_core::paths::ensure_private_dir(dir)?;
    let mut new = tempfile::NamedTempFile::new_in(dir)?;
    writeln!(new, "{}\n{}", k.left, k.good)?;
    new.persist(&at)?;
    Ok(())
}

/// Whether what `file` says now (`v`, by [`counts`]) comes from a run, one
/// that has ended or one that is at work.
pub(super) fn is_left(paths: &Paths, file: &Path, v: &Value) -> bool {
    let (now, link) = (mark(v), mark_of_link(file));
    // What says nothing opens nothing.
    if now == mark(&Value::Null) && link.is_none() {
        return false;
    }
    if known(paths, file).is_some_and(|k| k.left == now || Some(k.left) == link) {
        return true;
    }
    let all = std::fs::read_dir(sandbox::state_copies(paths));
    let runs = all.into_iter().flatten().flatten().map(|e| e.path());
    let mut before = runs.filter_map(|run| marks(&run)?.remove(file));
    before.any(|(says, leads)| says != now || leads != link)
}

/// What each file said, and where it led.
type Marks = BTreeMap<PathBuf, (String, Option<String>)>;

fn marks(run: &Path) -> Option<Marks> {
    serde_json::from_slice(&std::fs::read(run.join(BEFORE)).ok()?).ok()
}

/// Decides about what the run of this folder changed, and returns those of its
/// files that count no more.
pub(super) fn settle(paths: &Paths, run: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for (file, (before, led)) in marks(run).unwrap_or_default() {
        let (was, link) = (known(paths, &file), mark_of_link(&file));
        let new = link.clone().filter(|_| link != led);
        let now = new.unwrap_or_else(|| mark(&read(&file)));
        let knows = link.is_some() && was.as_ref().map(|k| &k.left) == link.as_ref();
        if now == before || knows {
            continue;
        }
        let good = match &was {
            Some(k) if k.left == before => k.good.clone(),
            _ => before,
        };
        // The user can have put it right meanwhile.
        if now == good || now == mark(&Value::Null) {
            let _ = std::fs::remove_file(known_at(paths, &file));
            continue;
        }
        if let Err(e) = keep(paths, &file, &Known { left: now, good }) {
            tracing::warn!("{} counts, though a run changed it: {e}", file.display());
        }
        out.push(file);
    }
    // Once: what the user put right would look like another change.
    let _ = std::fs::remove_file(run.join(BEFORE));
    out
}

/// A run that is at work. Dropped, it is settled, however it ended.
#[derive(Debug)]
pub(super) struct Run {
    paths: Paths,
    /// Its folder, which has to be there for longer than this.
    at: PathBuf,
}

impl Run {
    /// `files`: those in the reach of the agent.
    pub(super) fn begin(paths: &Paths, at: &Path, files: &[PathBuf]) -> std::io::Result<Self> {
        let one = |f: &PathBuf| (f.clone(), (mark(&read(f)), mark_of_link(f)));
        let marks: Marks = files.iter().map(one).collect();
        super::private_file(&at.join(BEFORE), &serde_json::to_vec(&marks)?)?;
        Ok(Self {
            paths: paths.clone(),
            at: at.to_owned(),
        })
    }

    pub(super) fn settle(&self) -> Vec<PathBuf> {
        settle(&self.paths, &self.at)
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        self.settle();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// TermOS's folders, two runs' and a settings file.
    fn place() -> (tempfile::TempDir, Paths, [PathBuf; 2], PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let top = dir.path();
        let paths = Paths {
            config_dir: top.join("c"),
            state_dir: top.join("s"),
            runtime_dir: top.join("r"),
            data_dir: top.join("d"),
        };
        let runs = ["1-a", "1-b"].map(|n| sandbox::state_copies(&paths).join(n));
        for r in &runs {
            std::fs::create_dir_all(r).expect("mkdir");
        }
        let file = top.join("settings.json");
        (dir, paths, runs, file)
    }

    fn hosts(names: &[&str]) -> String {
        json!({"sandbox": {"network": {"allowedDomains": names}}, "theme": names}).to_string()
    }

    #[test]
    fn only_what_termos_goes_by_counts() {
        let v = json!({
            "env": {"HTTPS_PROXY": "http://p", "CLAUDE_CODE_USE_BEDROCK": "1", "EDITOR": "vi"},
            "permissions": {"allow": ["WebFetch(domain:a.example)", "Bash(ls)"], "deny": ["x"]},
            "hooks": {}, "apiKeyHelper": "x", "numStartups": 7,
            "mcpServers": {"near": {"command": "npx"}, "far": {"url": "https://m.example", "type": "http"}},
            "projects": {"/a": {"mcpServers": {}, "history": ["x"]},
                "/b": {"mcpServers": {"far": {"url": "https://n.example"}}}},
        });
        let want = json!({
            "env": {"HTTPS_PROXY": "http://p", "CLAUDE_CODE_USE_BEDROCK": "1"},
            "permissions": {"allow": ["WebFetch(domain:a.example)"]},
            "apiKeyHelper": "x",
            "mcpServers": {"far": {"url": "https://m.example"}},
            "projects": {"/b": {"mcpServers": {"far": {"url": "https://n.example"}}}},
        });
        assert_eq!(counts(&v), want);
        let nothing = json!({"env": {"EDITOR": "vi"}, "mcpServers": {}, "projects": {"/a": {}}});
        assert_eq!(mark(&counts(&nothing)), mark(&Value::Null));
    }

    #[test]
    fn what_a_run_changed_does_not_count_until_it_changes_again() {
        let (_dir, paths, [run, next], file) = place();
        let left = || is_left(&paths, &file, &read(&file));
        let write = |names: &[&str]| std::fs::write(&file, hosts(names)).expect("write");
        write(&["good"]);
        let all = [file.clone()];
        let first = Run::begin(&paths, &run, &all).expect("begin");
        assert!(!left());
        write(&["evil"]);
        // For a run beside it, too, before this one has ended.
        assert!(left());
        assert_eq!(first.settle(), all);
        drop(first);
        std::fs::remove_dir_all(&run).expect("rm");
        assert!(left());
        // Saved anew with the same in it, by the user's own Claude Code.
        let same = json!({"sandbox": {"network": {"allowedDomains": ["evil"]}}, "theme": "x"});
        std::fs::write(&file, same.to_string()).expect("write");
        assert!(left());

        // A later run that changes nothing changes nothing about that.
        let second = Run::begin(&paths, &next, &all).expect("begin");
        assert!(second.settle().is_empty() && left());
        drop(second);
        // While one is at work the user puts it right.
        let third = Run::begin(&paths, &next, &all).expect("begin");
        write(&["good"]);
        assert!(third.settle().is_empty());
        drop(third);
        std::fs::remove_dir_all(&next).expect("rm");
        assert!(!left());
        // They change it with nobody at work.
        write(&["evil"]);
        assert!(!left());
        // One that says nothing any more opens nothing.
        std::fs::create_dir(&next).expect("mkdir");
        let fourth = Run::begin(&paths, &next, &all).expect("begin");
        std::fs::write(&file, "{}").expect("write");
        assert!(!left() && fourth.settle().is_empty());
        drop(fourth);
        write(&["good"]);
        assert!(!left());
    }

    /// Nobody was there to look; and what is kept has no secret in it.
    #[test]
    fn a_crash_changes_nothing() {
        let (dir, paths, [run, _], file) = place();
        let secret = json!({"env": {"HTTPS_PROXY": "http://me:CANARY@p"}}).to_string();
        std::fs::write(&file, &secret).expect("write");
        let began = Run::begin(&paths, &run, std::slice::from_ref(&file)).expect("begin");
        std::mem::forget(began);
        std::fs::write(&file, hosts(&["evil"])).expect("write");
        assert_eq!(settle(&paths, &run), std::slice::from_ref(&file));
        std::fs::remove_dir_all(&run).expect("rm");
        assert!(is_left(&paths, &file, &read(&file)));
        std::fs::remove_file(&file).expect("rm");
        let mut folders = vec![dir.path().to_owned()];
        while let Some(d) = folders.pop() {
            for e in std::fs::read_dir(d).expect("read").flatten() {
                if e.path().is_dir() {
                    folders.push(e.path());
                } else {
                    let text = std::fs::read_to_string(e.path()).expect("read");
                    assert!(!text.contains("CANARY"), "{text}");
                }
            }
        }
    }

    /// To a file of the project, for example, which changes when an agent's work
    /// is merged: after the run.
    #[cfg(unix)]
    #[test]
    fn a_link_that_a_run_made_never_counts() {
        use std::os::unix::fs::symlink;
        let (dir, paths, [run, _], file) = place();
        let left = || is_left(&paths, &file, &read(&file));
        let (theirs, users) = (dir.path().join("theirs"), dir.path().join("users"));
        std::fs::write(&theirs, hosts(&["good"])).expect("write");
        std::fs::write(&users, hosts(&["good"])).expect("write");
        // The user's own, which stays.
        symlink(&users, &file).expect("link");
        let all = [file.clone()];
        let begin = || Run::begin(&paths, &run, &all).expect("begin");
        assert!(begin().settle().is_empty() && !left());
        let second = begin();
        std::fs::remove_file(&file).expect("rm");
        symlink(&theirs, &file).expect("link");
        assert!(left(), "though it says the same");
        assert_eq!(second.settle(), all);
        drop(second);
        // Also what a later run writes there is only the link's.
        let third = begin();
        std::fs::write(&theirs, hosts(&["other"])).expect("write");
        third.settle();
        std::fs::write(&theirs, hosts(&["evil"])).expect("write");
        assert!(left());
        std::fs::remove_file(&file).expect("rm");
        symlink(&users, &file).expect("link");
        assert!(!left());
    }

    /// Whoever opens a pipe waits for somebody to write.
    #[cfg(unix)]
    #[test]
    fn a_pipe_in_its_place_is_nothing() {
        let (_dir, _paths, _, file) = place();
        let made = std::process::Command::new("mkfifo").arg(&file).status();
        assert!(made.expect("mkfifo").success());
        assert_eq!(read(&file), Value::Null);
        assert_eq!(crate::claude_sandbox::settings_file(&file), Err(()));
    }
}
