// SPDX-License-Identifier: GPL-3.0-or-later
//! Carrying a conversation from one account to another (M11a, D-097), so
//! a Claude Code or Codex window can continue under another account.
//!
//! - Claude Code keeps each conversation in
//!   `<account>/projects/<folder>/<id>.jsonl`, the folder named after the
//!   working directory (every character but ASCII letters and digits made
//!   `-`), with its sub-agents and tool results in `<id>/` beside it and
//!   file snapshots in `<account>/file-history/<id>/`. Folders can share a
//!   name (`my_app` and `my-app`), and a long one is cut short, so what
//!   the records say (`cwd`) decides. It resumes one from its file's path
//!   (`claude --resume <path>`).
//! - Codex keeps `<account>/sessions/YYYY/MM/DD/rollout-…-<id>.jsonl`,
//!   whose first line (`session_meta`) names the folder and the id; it
//!   finds one by id (`codex resume <id>`), looking through `sessions/`.
//!   Going back to an earlier turn starts a second file for the same
//!   conversation, `rollout-…-<id>_<file's own id>.jsonl`.
//!
//! - Gemini CLI keeps `<.gemini>/tmp/<project>/chats/session-…-<id>.jsonl`,
//!   the project's folder named in `projects.json` (with a
//!   `.project_root` file beside its chats), whose first line names the
//!   session; it resumes one by id (`gemini --resume <id>`).
//!
//! The files are copied, never moved: the first account keeps its copy.
//! These are the CLIs' own formats, not interfaces; only the names, the
//! folder in the records and the first line are read.

use std::io::{self, BufRead as _, Read, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::cli_agents::Tool;

/// A conversation an account's CLI keeps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conversation {
    pub tool: Tool,
    pub id: String,
    /// Its file.
    pub path: PathBuf,
    /// Its file, from the account's folder.
    pub relative: PathBuf,
}

/// The longest line read; a longer one is passed over.
pub(crate) const LONGEST_LINE: usize = 4 * 1024 * 1024;
/// How much of a log's start is read to find its first record.
const HEAD: u64 = 1024 * 1024;
/// The end of a log, where Claude Code looks for its name and for where it
/// was moved to (it writes them again as the log grows).
pub(crate) const TAIL: u64 = 64 * 1024;
/// The most logs opened to find a folder's conversation.
const OPENED: usize = 500;

/// Claude Code's folder name for a working directory (it replaces UTF-16
/// units: an emoji becomes `--`).
pub fn project_folder(cwd: &Path) -> String {
    let mut name = String::new();
    for c in cwd.to_string_lossy().chars() {
        if c.is_ascii_alphanumeric() {
            name.push(c);
        } else {
            name.extend(std::iter::repeat_n('-', c.len_utf16()));
        }
    }
    name
}

/// Reads line by line until `each` says stop (`false`); it gets each line
/// and how much was read with it. A line longer than `longest` is passed
/// over without being held, and so is one that is not UTF-8.
pub(crate) fn each_line(
    from: impl Read,
    longest: usize,
    each: &mut dyn FnMut(&str, u64) -> bool,
) -> io::Result<()> {
    let mut from = io::BufReader::with_capacity(64 * 1024, from);
    let mut line = Vec::new();
    let mut read = 0;
    loop {
        line.clear();
        let n = (&mut from)
            .take(longest as u64 + 1)
            .read_until(b'\n', &mut line)?;
        if n == 0 {
            return Ok(());
        }
        read += n as u64;
        if n > longest && line.last() != Some(&b'\n') {
            read += from.skip_until(b'\n')? as u64;
            continue;
        }
        if let Ok(line) = std::str::from_utf8(&line)
            && !each(line.trim(), read)
        {
            return Ok(());
        }
    }
}

fn modified(p: &Path) -> SystemTime {
    std::fs::metadata(p)
        .and_then(|m| m.modified())
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

/// `.jsonl` files directly in `dir`, newest first.
fn newest_jsonl(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|d| {
            d.flatten()
                .map(|e| e.path())
                .filter(|p| p.is_file() && p.extension().is_some_and(|x| x == "jsonl"))
                .collect()
        })
        .unwrap_or_default();
    files.sort_by_cached_key(|p| std::cmp::Reverse(modified(p)));
    files
}

/// Claude Code's conversations in one of its log folders, newest first:
/// not its sub-agents' logs (`agent-….jsonl`) nor the copies it sets aside
/// (`<id>.orphaned-….jsonl`).
fn claude_logs(dir: &Path) -> Vec<PathBuf> {
    let mut logs = newest_jsonl(dir);
    logs.retain(|p| {
        p.file_stem().and_then(|s| s.to_str()).is_some_and(|s| {
            !s.starts_with("agent-") && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
    });
    logs
}

/// The folder a Claude Code log says it is for.
enum Recorded {
    /// The conversation was moved to this one.
    Moved(PathBuf),
    /// Its first record was made here.
    First(PathBuf),
}

fn claude_folder(log: &Path) -> Option<Recorded> {
    let text = |line: &str, key: &str| {
        line.contains(&format!("\"{key}\":"))
            .then(|| serde_json::from_str::<serde_json::Value>(line).ok())
            .flatten()
            .and_then(|v| v.get(key).and_then(|f| f.as_str()).map(PathBuf::from))
            .filter(|f| !f.as_os_str().is_empty())
    };
    let mut file = std::fs::File::open(log).ok()?;
    let size = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(size.saturating_sub(TAIL))).ok()?;
    let mut moved = None;
    each_line((&file).take(TAIL), LONGEST_LINE, &mut |line, _| {
        if let Some(f) = text(line, "relocatedCwd") {
            moved = Some(f);
        }
        true
    })
    .ok()?;
    if let Some(f) = moved {
        return Some(Recorded::Moved(f));
    }
    file.seek(SeekFrom::Start(0)).ok()?;
    let mut first = None;
    each_line((&file).take(HEAD), LONGEST_LINE, &mut |line, _| {
        first = text(line, "cwd");
        first.is_none()
    })
    .ok()?;
    first.map(Recorded::First)
}

/// Whether two paths are the same folder.
fn same_folder(a: &Path, b: &Path) -> bool {
    let real = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_owned());
    a == b || real(a) == real(b)
}

/// Claude Code's newest conversation for `cwd`.
fn claude_latest(home: &Path, cwd: &Path) -> Option<PathBuf> {
    let projects = home.join("projects");
    let own = projects.join(project_folder(cwd));
    let here = claude_logs(&own)
        .into_iter()
        .find(|log| match claude_folder(log) {
            Some(Recorded::Moved(f)) => same_folder(&f, cwd),
            // Its first rows can be gone, and what is left be from after
            // a `cd` into a subfolder.
            Some(Recorded::First(f)) => f.starts_with(cwd) || same_folder(&f, cwd),
            None => true,
        });
    here.or_else(|| {
        // A long name is cut short, and it can be chosen
        // (`CLAUDE_CODE_PROJECT_DIR_NAME`): then only the records tell.
        let mut logs: Vec<PathBuf> = std::fs::read_dir(&projects)
            .ok()?
            .flatten()
            .map(|e| e.path())
            .filter(|p| *p != own)
            .flat_map(|p| claude_logs(&p))
            .collect();
        logs.sort_by_cached_key(|p| std::cmp::Reverse(modified(p)));
        logs.into_iter()
            .take(OPENED)
            .find(|log| match claude_folder(log) {
                Some(Recorded::Moved(f) | Recorded::First(f)) => same_folder(&f, cwd),
                None => false,
            })
    })
}

/// The newest conversation `tool` keeps in `home` for `cwd`.
pub fn latest(tool: Tool, home: &Path, cwd: &Path) -> Option<Conversation> {
    match tool {
        Tool::Claude => {
            let path = claude_latest(home, cwd)?;
            let id = path.file_stem()?.to_string_lossy().into_owned();
            let relative = path.strip_prefix(home).ok()?.to_owned();
            Some(Conversation {
                tool,
                id,
                path,
                relative,
            })
        }
        // Its folder is not looked into.
        Tool::Antigravity => None,
        Tool::Gemini => {
            let slug = gemini_project(home, cwd)?;
            let path = newest_jsonl(&home.join("tmp").join(&slug).join("chats"))
                .into_iter()
                .find(|p| {
                    p.file_name()
                        .is_some_and(|n| n.to_string_lossy().starts_with("session-"))
                })?;
            let id = first_line(&path)?
                .get("sessionId")
                .and_then(|i| i.as_str())?
                .to_owned();
            let relative = path.strip_prefix(home).ok()?.to_owned();
            Some(Conversation {
                tool,
                id,
                path,
                relative,
            })
        }
        Tool::Codex => {
            let mut files = Vec::new();
            walk(&home.join("sessions"), 4, &mut files);
            files.sort_by_cached_key(|p| std::cmp::Reverse(modified(p)));
            files.into_iter().take(OPENED).find_map(|path| {
                let (id, folder) = codex_meta(&path)?;
                if !same_folder(Path::new(&folder), cwd) {
                    return None;
                }
                let relative = path.strip_prefix(home).ok()?.to_owned();
                Some(Conversation {
                    tool,
                    id,
                    relative,
                    path,
                })
            })
        }
    }
}

/// The conversation `id` that `tool` keeps in `home` for `cwd`, if it is
/// still there (a hook's id, for restoring a pane, D-116).
pub fn find(tool: Tool, home: &Path, cwd: &Path, id: &str) -> Option<Conversation> {
    // Ids are file names; anything that could leave the folder is not one.
    if id.is_empty()
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return None;
    }
    let found = |path: PathBuf| {
        let relative = path.strip_prefix(home).ok()?.to_owned();
        Some(Conversation {
            tool,
            id: id.to_owned(),
            path,
            relative,
        })
    };
    match tool {
        Tool::Claude => {
            let projects = home.join("projects");
            let here = projects
                .join(project_folder(cwd))
                .join(format!("{id}.jsonl"));
            if here.is_file() {
                return found(here);
            }
            std::fs::read_dir(&projects)
                .ok()?
                .flatten()
                .map(|e| e.path().join(format!("{id}.jsonl")))
                .find(|p| p.is_file())
                .and_then(found)
        }
        Tool::Codex => {
            let mut files = Vec::new();
            walk(&home.join("sessions"), 4, &mut files);
            // A conversation taken back to an earlier turn goes on in a
            // newer file.
            files
                .into_iter()
                .filter(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .and_then(codex_thread)
                        == Some(id)
                })
                .max_by_key(|p| modified(p))
                .and_then(found)
        }
        Tool::Antigravity => None,
        Tool::Gemini => {
            let slug = gemini_project(home, cwd)?;
            newest_jsonl(&home.join("tmp").join(&slug).join("chats"))
                .into_iter()
                .find(|p| {
                    first_line(p)
                        .and_then(|v| {
                            v.get("sessionId")
                                .and_then(|i| i.as_str())
                                .map(str::to_owned)
                        })
                        .as_deref()
                        == Some(id)
                })
                .and_then(found)
        }
    }
}

fn walk(dir: &Path, depth: u32, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() && depth > 0 {
            walk(&p, depth - 1, out);
        } else if p
            .file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with("rollout-"))
            && p.extension().is_some_and(|x| x == "jsonl")
        {
            out.push(p);
        }
    }
}

fn first_line(path: &Path) -> Option<serde_json::Value> {
    let file = std::fs::File::open(path)
        .ok()?
        .take(LONGEST_LINE as u64 + 1);
    let mut first = None;
    each_line(file, LONGEST_LINE, &mut |line, _| {
        first = serde_json::from_str(line).ok();
        false
    })
    .ok()?;
    first
}

/// The conversation's id in the name of a Codex file:
/// `rollout-2026-11-04T10-00-00-<id>.jsonl`, or `<id>_<file's own id>`.
pub(crate) fn codex_thread(name: &str) -> Option<&str> {
    let rest = name.strip_prefix("rollout-")?.strip_suffix(".jsonl")?;
    let ids = rest.get("2026-11-04T10-00-00".len()..)?.strip_prefix('-')?;
    let id = ids.split_once('_').map_or(ids, |(thread, _)| thread);
    (!id.is_empty()).then_some(id)
}

/// Whether a Codex session is one of its own (a sub-agent, a review of
/// what it is about to run), by `session_meta`'s `source`: those are
/// `{"subagent": …}` and `{"internal": …}`. One it does not know is not.
pub(crate) fn codex_own(source: Option<&serde_json::Value>) -> bool {
    source.is_some_and(|s| {
        ["subagent", "internal"]
            .iter()
            .any(|k| s.get(k).is_some() || s.as_str() == Some(k))
    })
}

/// Gemini CLI's `projects.json`: folders and their project names.
pub(crate) fn gemini_projects(home: &Path) -> serde_json::Map<String, serde_json::Value> {
    std::fs::read_to_string(home.join("projects.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|v| v.get("projects").and_then(|p| p.as_object()).cloned())
        .unwrap_or_default()
}

/// Gemini CLI's project name for `cwd`.
fn gemini_project(home: &Path, cwd: &Path) -> Option<String> {
    let projects = gemini_projects(home);
    let real = cwd.canonicalize().unwrap_or_else(|_| cwd.to_owned());
    [cwd, real.as_path()].iter().find_map(|p| {
        projects
            .get(&p.display().to_string())
            .and_then(|v| v.as_str())
            .map(str::to_owned)
    })
}

/// Copies a Gemini CLI session into another account's folder, under the
/// project name that account uses for the folder (recording one when it
/// has none).
fn carry_gemini(c: &Conversation, to: &Path) -> io::Result<Conversation> {
    let project_dir = c.path.parent().and_then(Path::parent);
    let slug = project_dir
        .and_then(Path::file_name)
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "project".into());
    let root = project_dir
        .and_then(|d| std::fs::read_to_string(d.join(".project_root")).ok())
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty());
    let mut projects = gemini_projects(to);
    let slug = match &root {
        Some(r) => match projects.get(r).and_then(|v| v.as_str()) {
            Some(theirs) => theirs.to_owned(),
            None => {
                projects.insert(r.clone(), serde_json::Value::String(slug.clone()));
                let body = serde_json::json!({ "projects": projects });
                std::fs::create_dir_all(to)?;
                std::fs::write(
                    to.join("projects.json"),
                    serde_json::to_string_pretty(&body).map_err(io::Error::other)?,
                )?;
                slug
            }
        },
        None => slug,
    };
    let dir = to.join("tmp").join(&slug);
    std::fs::create_dir_all(dir.join("chats"))?;
    if let Some(r) = &root
        && !dir.join(".project_root").exists()
    {
        std::fs::write(dir.join(".project_root"), r)?;
    }
    let name = c.path.file_name().unwrap_or_default();
    let dest = dir.join("chats").join(name);
    std::fs::copy(&c.path, &dest)?;
    Ok(Conversation {
        tool: c.tool,
        id: c.id.clone(),
        relative: dest.strip_prefix(to).unwrap_or(&dest).to_owned(),
        path: dest,
    })
}

/// A Codex session's id and folder, from its first line; none when it is
/// one of Codex's own.
fn codex_meta(path: &Path) -> Option<(String, String)> {
    let v = first_line(path)?;
    if v.get("type").and_then(|t| t.as_str()) != Some("session_meta") {
        return None;
    }
    let p = v.get("payload")?;
    if codex_own(p.get("source")) {
        return None;
    }
    let id = p.get("id").and_then(|i| i.as_str())?.to_owned();
    let cwd = p.get("cwd").and_then(|c| c.as_str())?.to_owned();
    Some((id, cwd))
}

fn copy_tree(src: &Path, dst: &Path) -> io::Result<()> {
    if src.is_dir() {
        std::fs::create_dir_all(dst)?;
        for e in std::fs::read_dir(src)?.flatten() {
            copy_tree(&e.path(), &dst.join(e.file_name()))?;
        }
        Ok(())
    } else {
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(src, dst).map(|_| ())
    }
}

/// Copies `c` (from the account folder `from`) into the account folder
/// `to`; the copy, to resume.
pub fn carry(c: &Conversation, from: &Path, to: &Path) -> io::Result<Conversation> {
    if c.tool == Tool::Gemini {
        return carry_gemini(c, to);
    }
    let dest = to.join(&c.relative);
    copy_tree(&c.path, &dest)?;
    if c.tool == Tool::Claude {
        // Its sub-agents and tool results, and its file snapshots.
        let beside = c.path.with_extension("");
        if beside.is_dir() {
            copy_tree(&beside, &dest.with_extension(""))?;
        }
        let history = from.join("file-history").join(&c.id);
        if history.is_dir() {
            copy_tree(&history, &to.join("file-history").join(&c.id))?;
        }
    }
    Ok(Conversation {
        tool: c.tool,
        id: c.id.clone(),
        path: dest,
        relative: c.relative.clone(),
    })
}

/// The arguments that continue `c` (already in the account's folder).
pub fn resume_args(c: &Conversation) -> Vec<String> {
    // The id can be out of a file that an agent in the sandbox wrote, and this
    // window outside of it: that must not become an option (D-166).
    if c.id.starts_with('-') {
        tracing::warn!("a conversation of {} has no id", c.tool.title());
        return Vec::new();
    }
    match c.tool {
        Tool::Claude => vec!["--resume".into(), c.path.display().to_string()],
        Tool::Codex => vec!["resume".into(), c.id.clone()],
        Tool::Gemini => vec!["--resume".into(), c.id.clone()],
        Tool::Antigravity => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A sandboxed Codex writes in the folder where one outside looks for its
    /// newest conversation.
    #[test]
    fn an_id_is_no_option() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sessions = dir.path().join("sessions/2026/12/29");
        std::fs::create_dir_all(&sessions).expect("mkdir");
        let work = dir.path().display().to_string();
        for (id, args) in [("0199-ab", 2), ("--dangerous", 0)] {
            let meta = serde_json::json!({
                "type": "session_meta", "payload": { "id": id, "cwd": work },
            });
            let file = sessions.join("rollout-1.jsonl");
            std::fs::write(file, format!("{meta}\n")).expect("write");
            let c = latest(Tool::Codex, dir.path(), dir.path()).expect("one");
            assert_eq!((c.id.as_str(), resume_args(&c).len()), (id, args));
        }
    }

    #[test]
    fn a_gemini_session_moves_to_the_other_accounts_project() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (a, b) = (dir.path().join("a/.gemini"), dir.path().join("b/.gemini"));
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).expect("mkdir");
        let w = work.display().to_string();
        let chats = a.join("tmp/work/chats");
        std::fs::create_dir_all(&chats).expect("mkdir");
        std::fs::write(
            a.join("projects.json"),
            format!("{{\"projects\":{{{:?}:\"work\"}}}}", w),
        )
        .expect("write");
        std::fs::write(a.join("tmp/work/.project_root"), &w).expect("write");
        std::fs::write(
            chats.join("session-2026-11-05T10-00-abcd1234.jsonl"),
            "{\"sessionId\":\"abcd1234-0000\",\"projectHash\":\"x\"}\n{\"id\":\"m1\",\"type\":\"user\"}\n",
        )
        .expect("write");
        let c = latest(Tool::Gemini, &a, &work).expect("found");
        assert_eq!(c.id, "abcd1234-0000");
        // The other account already calls the folder something else.
        std::fs::create_dir_all(&b).expect("mkdir");
        std::fs::write(
            b.join("projects.json"),
            format!("{{\"projects\":{{{:?}:\"work-1\"}}}}", w),
        )
        .expect("write");
        let copied = carry(&c, &a, &b).expect("carry");
        assert!(copied.path.starts_with(b.join("tmp/work-1/chats")));
        assert!(c.path.exists(), "copied, not moved");
        assert_eq!(latest(Tool::Gemini, &b, &work).expect("there").id, c.id);
        assert_eq!(resume_args(&copied), ["--resume", "abcd1234-0000"]);
        // One that has never seen the folder learns its name.
        let fresh = dir.path().join("c/.gemini");
        carry(&c, &a, &fresh).expect("carry");
        assert_eq!(latest(Tool::Gemini, &fresh, &work).expect("there").id, c.id);
    }

    #[test]
    fn claude_names_folders_after_the_working_directory() {
        assert_eq!(
            project_folder(Path::new("/home/a/my.proj")),
            "-home-a-my-proj"
        );
        assert_eq!(
            project_folder(Path::new("/Users/you/my project")),
            "-Users-you-my-project"
        );
    }

    #[test]
    fn a_claude_conversation_is_carried_with_its_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (from, to) = (dir.path().join("a"), dir.path().join("b"));
        let cwd = Path::new("/w/proj");
        let folder = from.join("projects").join(project_folder(cwd));
        std::fs::create_dir_all(folder.join("old-id")).expect("mkdir");
        std::fs::write(folder.join("old-id.jsonl"), "{\"old\":1}\n").expect("write");
        // A moment later: the newer one.
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(folder.join("new-id.jsonl"), "{\"new\":1}\n").expect("write");
        std::fs::create_dir_all(folder.join("new-id/subagents")).expect("mkdir");
        std::fs::write(folder.join("new-id/subagents/a.jsonl"), "{}").expect("write");
        std::fs::create_dir_all(from.join("file-history/new-id")).expect("mkdir");
        std::fs::write(from.join("file-history/new-id/f"), "snap").expect("write");

        let c = latest(Tool::Claude, &from, cwd).expect("found");
        assert_eq!(c.id, "new-id");
        let moved = carry(&c, &from, &to).expect("carried");
        let dest = to
            .join("projects")
            .join(project_folder(cwd))
            .join("new-id.jsonl");
        assert_eq!(moved.path, dest);
        assert_eq!(
            std::fs::read_to_string(&dest).expect("read"),
            "{\"new\":1}\n"
        );
        assert!(
            to.join("projects/-w-proj/new-id/subagents/a.jsonl")
                .exists()
        );
        assert!(to.join("file-history/new-id/f").exists());
        assert!(c.path.exists(), "copied, not moved");
        assert_eq!(
            resume_args(&moved),
            ["--resume", dest.to_string_lossy().as_ref()]
        );
        assert!(latest(Tool::Claude, &from, Path::new("/elsewhere")).is_none());
    }

    #[test]
    fn a_codex_session_is_found_by_its_folder_and_resumed_by_id() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (from, to) = (dir.path().join("a"), dir.path().join("b"));
        let day = from.join("sessions/2026/11/04");
        std::fs::create_dir_all(&day).expect("mkdir");
        let cwd = dir.path().join("proj");
        std::fs::create_dir_all(&cwd).expect("mkdir");
        let meta = |id: &str, cwd: &Path| {
            format!(
                "{{\"timestamp\":\"2026-11-04T10:00:00Z\",\"type\":\"session_meta\",\"payload\":{{\"id\":\"{id}\",\"cwd\":{}}}}}\n{{\"type\":\"response_item\",\"payload\":{{\"text\":\"SECRET\"}}}}\n",
                serde_json::Value::from(cwd.display().to_string())
            )
        };
        std::fs::write(
            day.join("rollout-2026-11-04T10-00-00-aaa.jsonl"),
            meta("aaa", &cwd),
        )
        .expect("write");
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(
            day.join("rollout-2026-11-04T10-05-00-other.jsonl"),
            meta("other", Path::new("/somewhere/else")),
        )
        .expect("write");
        let c = latest(Tool::Codex, &from, &cwd).expect("found");
        assert_eq!(c.id, "aaa", "the newest for this folder, not the newest");
        let moved = carry(&c, &from, &to).expect("carried");
        assert!(
            to.join("sessions/2026/11/04/rollout-2026-11-04T10-00-00-aaa.jsonl")
                .exists()
        );
        assert_eq!(resume_args(&moved), ["resume", "aaa"]);
    }

    #[test]
    fn a_conversation_is_found_by_its_id() {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path().join("claude");
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).expect("mkdir");
        let folder = home.join("projects").join(project_folder(&work));
        std::fs::create_dir_all(&folder).expect("mkdir");
        std::fs::write(folder.join("abc-1.jsonl"), "{}\n").expect("write");
        std::fs::write(folder.join("newer.jsonl"), "{}\n").expect("write");
        let c = find(Tool::Claude, &home, &work, "abc-1").expect("found");
        assert_eq!(c.path, folder.join("abc-1.jsonl"));
        assert!(find(Tool::Claude, &home, &work, "gone").is_none());
        assert!(find(Tool::Claude, &home, &work, "../x").is_none());
        // Codex: by the id at the end of the file name.
        let codex = dir.path().join("codex");
        let day = codex.join("sessions/2026/11/05");
        std::fs::create_dir_all(&day).expect("mkdir");
        std::fs::write(day.join("rollout-2026-11-05T10-00-00-t-99.jsonl"), "{}\n").expect("write");
        assert!(find(Tool::Codex, &codex, &work, "t-99").is_some());
        assert!(find(Tool::Codex, &codex, &work, "t-9").is_none());
    }

    #[test]
    fn a_line_that_is_too_long_is_passed_over_whole() {
        let text = b"ab\n123456789{}\n \xff\n12345\ncd";
        let mut lines = Vec::new();
        each_line(&text[..], 5, &mut |line, read| {
            lines.push((line.to_owned(), read));
            true
        })
        .expect("read");
        let lines: Vec<(&str, u64)> = lines.iter().map(|(l, n)| (l.as_str(), *n)).collect();
        assert_eq!(lines, [("ab", 3), ("12345", 24), ("cd", 26)]);
    }

    /// Writes a Claude Code log whose first row was made in `cwd`.
    fn claude_log(home: &Path, folder: &str, id: &str, cwd: &str) -> PathBuf {
        let dir = home.join("projects").join(folder);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join(format!("{id}.jsonl"));
        let row = serde_json::json!({ "type": "user", "cwd": cwd });
        std::fs::write(&path, format!("{{\"type\":\"mode\"}}\n{row}\n")).expect("write");
        path
    }

    fn at(path: &Path, seconds: u64) {
        std::fs::File::options()
            .write(true)
            .open(path)
            .and_then(|f| {
                f.set_modified(
                    SystemTime::UNIX_EPOCH
                        + std::time::Duration::from_secs(1_790_000_000 + seconds),
                )
            })
            .expect("time");
    }

    #[test]
    fn a_folder_whose_name_only_starts_the_same_is_another_project() {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path();
        claude_log(home, "-w-app-old", "c1", "/w/app-old");
        for cwd in ["/w/app", "/w/ap", "/w", "/"] {
            assert_eq!(latest(Tool::Claude, home, Path::new(cwd)), None, "{cwd}");
        }
        // Nothing in the log says whose it is: still not this folder's.
        std::fs::write(home.join("projects/-w-app-old/c1.jsonl"), "{}\n").expect("write");
        assert_eq!(latest(Tool::Claude, home, Path::new("/w/app")), None);
    }

    #[test]
    fn two_projects_that_share_a_log_folder_are_told_apart() {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path();
        at(&claude_log(home, "-w-my-app", "under", "/w/my_app"), 1);
        at(&claude_log(home, "-w-my-app", "dash", "/w/my-app"), 2);
        let id = |cwd: &str| latest(Tool::Claude, home, Path::new(cwd)).map(|c| c.id);
        assert_eq!(id("/w/my_app").as_deref(), Some("under"));
        assert_eq!(id("/w/my-app").as_deref(), Some("dash"));
        assert_eq!(id("/w/my.app"), None);
        // One that began in the folder and whose first rows were trimmed
        // after a `cd` is still the folder's.
        at(&claude_log(home, "-w-my-app", "deep", "/w/my-app/src"), 3);
        assert_eq!(id("/w/my-app").as_deref(), Some("deep"));
        // One that was moved to another folder is that folder's.
        let moved = claude_log(home, "-w-my-app", "moved", "/w/my-app");
        let mut text = std::fs::read_to_string(&moved).expect("read");
        text.push_str("{\"type\":\"relocated\",\"relocatedCwd\":\"/w/my_app\"}\n");
        std::fs::write(&moved, text).expect("write");
        at(&moved, 4);
        assert_eq!(id("/w/my-app").as_deref(), Some("deep"));
        assert_eq!(id("/w/my_app").as_deref(), Some("moved"));
    }

    #[test]
    fn a_log_folder_with_a_cut_or_chosen_name_is_known_by_its_records() {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path();
        let long = format!("/w/{}", "deep/".repeat(60));
        let long = long.trim_end_matches('/');
        let start: String = project_folder(Path::new(long)).chars().take(200).collect();
        at(
            &claude_log(
                home,
                &format!("{start}-abc123"),
                "other",
                &format!("{long}x"),
            ),
            2,
        );
        assert_eq!(latest(Tool::Claude, home, Path::new(long)), None);
        at(
            &claude_log(home, &format!("{start}-def456"), "mine", long),
            1,
        );
        let c = latest(Tool::Claude, home, Path::new(long)).expect("found");
        assert_eq!(c.id, "mine");
        at(&claude_log(home, "work", "chosen", "/w/app"), 1);
        let c = latest(Tool::Claude, home, Path::new("/w/app")).expect("found");
        assert_eq!(c.id, "chosen");
    }

    #[test]
    fn set_aside_copies_and_sub_agents_are_no_conversations() {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path();
        let id = "11111111-2222-4333-8444-555555555555";
        at(&claude_log(home, "-w-app", id, "/w/app"), 1);
        at(
            &claude_log(home, "-w-app", &format!("{id}.orphaned-17-ab"), "/w/app"),
            2,
        );
        at(&claude_log(home, "-w-app", "agent-a1b2c3", "/w/app"), 3);
        let c = latest(Tool::Claude, home, Path::new("/w/app")).expect("found");
        assert_eq!(c.id, id);
    }

    #[test]
    fn claude_makes_two_dashes_of_an_emoji() {
        // It replaces UTF-16 units, not characters.
        assert_eq!(project_folder(Path::new("/w/é\u{1f980}x")), "-w----x");
    }

    fn codex_log(home: &Path, name: &str, id: &str, source: serde_json::Value) -> PathBuf {
        let day = home.join("sessions/2026/11/04");
        std::fs::create_dir_all(&day).expect("mkdir");
        let path = day.join(format!("rollout-2026-11-04T10-00-00-{name}.jsonl"));
        let meta = serde_json::json!({
            "type": "session_meta",
            "payload": { "id": id, "cwd": "/w/app", "source": source },
        });
        std::fs::write(&path, format!("{meta}\n")).expect("write");
        path
    }

    #[test]
    fn codexs_own_sessions_are_not_the_folders_conversation() {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path();
        use serde_json::json;
        at(&codex_log(home, "a1", "a1", json!("cli")), 1);
        at(
            &codex_log(
                home,
                "a2",
                "a2",
                json!({ "subagent": { "thread_spawn": { "depth": 1 } } }),
            ),
            2,
        );
        at(
            &codex_log(home, "a3", "a3", json!({ "internal": "guardian" })),
            3,
        );
        let id = || latest(Tool::Codex, home, Path::new("/w/app")).map(|c| c.id);
        assert_eq!(id().as_deref(), Some("a1"));
        // A source this version does not know is a conversation.
        at(&codex_log(home, "a4", "a4", json!({ "custom": "x" })), 4);
        assert_eq!(id().as_deref(), Some("a4"));
    }

    #[test]
    fn a_reverted_codex_thread_is_found_in_its_newest_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path();
        let source = serde_json::json!("cli");
        at(&codex_log(home, "t-1", "t-1", source.clone()), 1);
        let reverted = codex_log(home, "t-1_r-2", "t-1", source);
        at(&reverted, 2);
        let c = find(Tool::Codex, home, Path::new("/w/app"), "t-1").expect("found");
        assert_eq!(c.path, reverted);
        // The second part names the file, not the thread.
        assert_eq!(find(Tool::Codex, home, Path::new("/w/app"), "r-2"), None);
        assert_eq!(find(Tool::Codex, home, Path::new("/w/app"), "1"), None);
    }
}
