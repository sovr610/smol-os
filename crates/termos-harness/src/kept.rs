// SPDX-License-Identifier: GPL-3.0-or-later
//! Plans as files (M12f, D-179): `<state>/plans/<id>.json`, one for each plan
//! that the user approved.
//!
//! A run reads what is done and goes on with the rest, whether its window was
//! closed, TermOS started again or a plan's limit was reached: it is the same
//! for all of them. The file is written when something came to an end or began,
//! not for each line of an agent.
//!
//! Whoever works on a plan holds its lock file. A file that says "running" and
//! is held by nobody is of a run that was cut off.
//!
//! Keys and passwords in the texts are masked in the file (D-017).

use std::collections::BTreeSet;
use std::io;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use termos_ai::redact::Redactor;
use termos_devkit::lock::{self, Held};

use crate::events::Tokens;
use crate::plan::{Plan, Task};
use crate::runner::TaskState;

/// What the files are written as. A newer one is left alone.
const VERSION: u32 = 1;
/// The most that is read of one.
const LONGEST: u64 = 8 * 1024 * 1024;
/// So many finished ones stay, and so long.
const FINISHED: usize = 50;
const DAYS: i64 = 30;

/// When a plan starts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Start {
    /// When those before it in the queue are done.
    #[default]
    Turn,
    /// Not before this time (Unix seconds); then it is its turn.
    At(i64),
    /// When that plan is done, on top of its result.
    After(String),
}

/// Where a plan stands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Stand {
    /// Approved, and not begun.
    Queued,
    Running,
    /// For a plan's limit to reset; then it goes on by itself.
    Waits {
        until: i64,
    },
    /// It goes on when the user says so: why. With a time, that is when it
    /// could.
    Asks {
        why: String,
        until: Option<i64>,
    },
    Finished {
        failed: usize,
    },
}

/// Who began with a task and did not finish it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct Begun {
    /// The backend's name in the settings.
    pub backend: String,
    pub model: Option<String>,
    pub account: Option<String>,
    pub session: Option<String>,
    /// What that session has used.
    pub tokens: Tokens,
    pub cost: Option<f64>,
    /// The name of the worktree with its work.
    pub worktree: Option<String>,
    /// It reached its plan's limit.
    pub limit: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct KeptTask {
    pub task: Task,
    pub state: TaskState,
    #[serde(default)]
    pub result: Option<String>,
    #[serde(default)]
    pub by: Option<String>,
    #[serde(default)]
    pub backend: Option<String>,
    #[serde(default)]
    pub tokens: Tokens,
    #[serde(default)]
    pub cost: Option<f64>,
    #[serde(default)]
    pub estimate: Option<f64>,
    #[serde(default)]
    pub tried: Vec<String>,
    /// What the user told its agent, and it read.
    #[serde(default)]
    pub told: Vec<String>,
    /// Whose conversation it is: of a task that is not done, to go on; of one
    /// that is, for what a review finds.
    #[serde(default)]
    pub begun: Option<Begun>,
}

/// What a project's setup made in the plan's worktree, as it left it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SetUp {
    /// The files and folders that git ignores: the other worktrees get them.
    pub files: Vec<String>,
    /// Those of them that the project's commands name.
    pub scripts: termos_devkit::trust::Made,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct Kept {
    pub version: u32,
    pub id: String,
    pub project: PathBuf,
    pub goal: String,
    #[serde(default)]
    pub summary: String,
    pub stand: Stand,
    #[serde(default)]
    pub start: Start,
    /// It does not start by itself: why.
    #[serde(default)]
    pub held: Option<String>,
    /// Its place in the queue: the lowest first.
    #[serde(default)]
    pub order: i64,
    /// Unix seconds.
    pub created: i64,
    #[serde(default)]
    pub changed: i64,
    /// The name of its worktree, once it has one.
    #[serde(default)]
    pub worktree: Option<String>,
    /// The branch of that worktree, with the result.
    #[serde(default)]
    pub branch: Option<String>,
    /// The branch it began on top of, if not the project's.
    #[serde(default)]
    pub base: Option<String>,
    /// What the project's setup made in it, before any task: the setup does
    /// not run again once an agent's work can be there.
    #[serde(default)]
    pub set_up: Option<SetUp>,
    /// How often in a row it waited for a limit and got no further.
    #[serde(default)]
    pub waited: u32,
    #[serde(default)]
    pub spent: f64,
    /// The agent that asked for it (`delegate_task`).
    #[serde(default)]
    pub asked_by: Option<String>,
    pub tasks: Vec<KeptTask>,
}

/// Goals, prompts and answers are in it.
impl std::fmt::Debug for Kept {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Kept")
            .field("id", &self.id)
            .field("stand", &self.stand)
            .field("start", &self.start)
            .finish_non_exhaustive()
    }
}

/// Why a file is no plan.
#[derive(Debug, thiserror::Error)]
pub enum KeptError {
    #[error("{0}")]
    Io(#[from] io::Error),
    #[error("it is not a kept plan: {0}")]
    Invalid(String),
    #[error("a newer TermOS wrote it")]
    Newer,
}

/// Now, in Unix seconds.
pub fn now() -> i64 {
    jiff::Timestamp::now().as_second()
}

/// Whether `id` can be a plan's: it names files and worktrees.
pub fn is_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id.starts_with(|c: char| c.is_ascii_alphanumeric())
        && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// Whether it can name a branch or a worktree: nothing that git takes for an
/// option or a way out of a folder.
fn is_name(name: &str) -> bool {
    let fine = |c: char| c.is_alphanumeric() || "-_./".contains(c);
    !name.is_empty()
        && name.len() <= 255
        && name.chars().all(fine)
        && !name.starts_with(['-', '/', '.'])
        && !name.contains("..")
}

impl Kept {
    pub fn plan(&self) -> Plan {
        Plan {
            goal: self.goal.clone(),
            summary: self.summary.clone(),
            tasks: self.tasks.iter().map(|t| t.task.clone()).collect(),
        }
    }

    pub fn is_over(&self) -> bool {
        matches!(self.stand, Stand::Finished { .. })
    }

    /// How many of its tasks are done.
    pub fn done(&self) -> usize {
        let done = |t: &&KeptTask| t.state == TaskState::Done;
        self.tasks.iter().filter(done).count()
    }

    /// The same with keys and passwords masked.
    fn masked(&self) -> Self {
        let r = Redactor::new();
        let mut k = self.clone();
        let one = |s: &mut String| *s = r.text(s);
        one(&mut k.goal);
        one(&mut k.summary);
        for t in &mut k.tasks {
            one(&mut t.task.title);
            one(&mut t.task.prompt);
            t.result.iter_mut().for_each(one);
            t.tried.iter_mut().for_each(one);
            t.told.iter_mut().for_each(one);
            if let TaskState::Failed(why) | TaskState::Skipped(why) = &mut t.state {
                one(why);
            }
        }
        if let Stand::Asks { why, .. } = &mut k.stand {
            one(why);
        }
        k
    }
}

/// Reads the file of the plan `id`.
pub fn parse(id: &str, text: &str) -> Result<Kept, KeptError> {
    #[derive(Deserialize)]
    struct Version {
        version: u32,
    }
    let invalid = |e: serde_json::Error| KeptError::Invalid(e.to_string());
    let v: Version = serde_json::from_str(text).map_err(invalid)?;
    if v.version > VERSION {
        return Err(KeptError::Newer);
    }
    let k: Kept = serde_json::from_str(text).map_err(invalid)?;
    let wrong = |why: &str| Err(KeptError::Invalid(why.to_owned()));
    if k.id != id || !is_id(id) {
        return wrong("its name is another plan's");
    }
    if !k.project.is_absolute() {
        return wrong("it names no project");
    }
    let mut names = k
        .base
        .iter()
        .chain(&k.worktree)
        .chain(&k.branch)
        .collect::<Vec<_>>();
    let files = k.set_up.iter().flat_map(|s| &s.files);
    if files
        .map(Path::new)
        .any(|f| !f.components().all(|c| matches!(c, Component::Normal(_))))
    {
        return wrong("its setup made something outside of it");
    }
    let trees = k.tasks.iter().filter_map(|t| t.begun.as_ref());
    names.extend(trees.filter_map(|b| b.worktree.as_ref()));
    if !names.into_iter().all(|n| is_name(n)) {
        return wrong("it names something that is no worktree");
    }
    if matches!(&k.start, Start::After(other) if !is_id(other) || *other == k.id) {
        return wrong("it waits for something that is no plan");
    }
    k.plan()
        .check(0)
        .map_err(|e| KeptError::Invalid(e.to_string()))?;
    Ok(k)
}

/// The folder of the plans.
#[derive(Debug, Clone)]
pub struct Store {
    dir: PathBuf,
}

impl Store {
    pub fn new(state_dir: &Path) -> Self {
        Self {
            dir: state_dir.join("plans"),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn file(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    fn lock_file(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.lock"))
    }

    pub fn load(&self, id: &str) -> Result<Kept, KeptError> {
        use std::io::Read as _;
        if !is_id(id) {
            return Err(KeptError::Invalid("no such name".into()));
        }
        let mut text = String::new();
        let file = std::fs::File::open(self.file(id))?;
        if file.metadata()?.len() > LONGEST {
            return Err(KeptError::Invalid("it is too long".into()));
        }
        file.take(LONGEST).read_to_string(&mut text)?;
        parse(id, &text)
    }

    /// All that can be read, as the queue has them; what cannot is in the log.
    pub fn all(&self) -> Vec<Kept> {
        let entries = std::fs::read_dir(&self.dir).into_iter().flatten().flatten();
        let mut all: Vec<Kept> = entries
            .filter_map(|e| {
                let name = e.file_name().into_string().ok()?;
                let id = name
                    .strip_suffix(".json")
                    .filter(|id| is_id(id))?
                    .to_owned();
                self.load(&id)
                    .inspect_err(|e| tracing::warn!("plan {id} is left alone: {e}"))
                    .ok()
            })
            .collect();
        all.sort_by(|a, b| (a.order, a.created, &a.id).cmp(&(b.order, b.created, &b.id)));
        all
    }

    /// Writes it, with keys masked.
    pub fn save(&self, kept: &Kept) -> io::Result<()> {
        if !is_id(&kept.id) {
            return Err(io::Error::other("a plan without a name"));
        }
        let mut k = kept.masked();
        k.version = VERSION;
        k.changed = now();
        let text = serde_json::to_vec_pretty(&k).map_err(io::Error::other)?;
        lock::write_whole(&self.file(&k.id), &text)
    }

    /// Changes one that nobody works on. `None`: somebody does, or it is gone.
    pub fn change(&self, id: &str, f: impl FnOnce(&mut Kept)) -> io::Result<Option<Kept>> {
        let Some(_held) = self.hold(id)? else {
            return Ok(None);
        };
        let Ok(mut k) = self.load(id) else {
            return Ok(None);
        };
        f(&mut k);
        self.save(&k)?;
        Ok(Some(k))
    }

    /// Removes one that nobody works on; whether it is gone.
    pub fn remove(&self, id: &str) -> io::Result<bool> {
        let Some(held) = self.hold(id)? else {
            return Ok(false);
        };
        let gone = std::fs::remove_file(self.file(id));
        drop(held);
        let _ = std::fs::remove_file(self.lock_file(id));
        match gone {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(true),
        }
    }

    /// To work on it; `None`: somebody does.
    pub fn hold(&self, id: &str) -> io::Result<Option<Held>> {
        if !is_id(id) {
            return Err(io::Error::other("no such plan"));
        }
        lock::hold(&self.lock_file(id))
    }

    pub fn is_held(&self, id: &str) -> bool {
        is_id(id) && lock::since(&self.lock_file(id)).is_some()
    }

    /// The place after all others.
    pub fn last(&self) -> i64 {
        let all = self.all();
        all.iter().map(|k| k.order).max().unwrap_or(0) + 1
    }

    /// Takes away old ones that are finished, and nobody waits for.
    pub fn tidy(&self) {
        let all = self.all();
        let wanted: BTreeSet<&str> = all
            .iter()
            .filter_map(|k| match &k.start {
                Start::After(id) if !k.is_over() => Some(id.as_str()),
                _ => None,
            })
            .collect();
        let mut over: Vec<&Kept> = all.iter().filter(|k| k.is_over()).collect();
        over.sort_by_key(|k| std::cmp::Reverse(k.changed));
        let old = now() - DAYS * 24 * 3600;
        for (i, k) in over.into_iter().enumerate() {
            if (i >= FINISHED || k.changed < old)
                && !wanted.contains(k.id.as_str())
                && let Err(e) = self.remove(&k.id)
            {
                tracing::warn!("the old plan {} stays: {e}", k.id);
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use termos_core::config::harness::TaskKind;

    use super::*;

    pub(crate) fn kept(id: &str) -> Kept {
        let task = Task {
            id: "t1".into(),
            kind: TaskKind::Coding,
            title: "Do it".into(),
            prompt: "Do it.".into(),
            depends_on: Vec::new(),
            backend: None,
        };
        Kept {
            version: VERSION,
            id: id.into(),
            project: std::env::temp_dir(),
            goal: "g".into(),
            summary: String::new(),
            stand: Stand::Queued,
            start: Start::Turn,
            held: None,
            order: 1,
            created: 1,
            changed: 0,
            worktree: None,
            branch: None,
            base: None,
            set_up: None,
            waited: 0,
            spent: 0.0,
            asked_by: None,
            tasks: vec![KeptTask {
                task,
                state: TaskState::Waiting,
                result: None,
                by: None,
                backend: None,
                tokens: Tokens::default(),
                cost: None,
                estimate: None,
                tried: Vec::new(),
                told: Vec::new(),
                begun: None,
            }],
        }
    }

    #[test]
    fn a_plan_comes_back_as_it_was_and_without_its_keys() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::new(dir.path());
        assert!(store.all().is_empty());
        let mut k = kept("p-1");
        k.stand = Stand::Asks {
            why: "x".into(),
            until: Some(5),
        };
        k.start = Start::After("p-0".into());
        k.tasks[0].state = TaskState::Failed("why".into());
        k.tasks[0].begun = Some(Begun {
            backend: "claude".into(),
            session: Some("s".into()),
            worktree: Some("plan-p-1-t1".into()),
            ..Begun::default()
        });
        store.save(&k).expect("save");
        let back = store.load("p-1").expect("load");
        assert!(back.changed > 0);
        assert_eq!(
            back,
            Kept {
                changed: back.changed,
                ..k.clone()
            }
        );

        let key = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";
        k.goal = format!("use {key}");
        k.tasks[0].result = Some(key.into());
        k.tasks[0].told = vec![key.into()];
        store.save(&k).expect("save");
        let text = std::fs::read_to_string(store.file("p-1")).expect("read");
        assert!(!text.contains("ghp_abc"), "{text}");
    }

    #[test]
    fn who_works_on_it_holds_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::new(dir.path());
        store.save(&kept("a")).expect("save");
        let held = store.hold("a").expect("io").expect("free");
        assert!(store.is_held("a") && !store.is_held("b"));
        assert!(store.change("a", |k| k.order = 9).expect("io").is_none());
        assert!(!store.remove("a").expect("io"));
        drop(held);
        assert!(!store.is_held("a"));
        let k = store.change("a", |k| k.order = 9).expect("io");
        assert_eq!(k.expect("free").order, 9);
        assert_eq!(store.last(), 10);
        assert!(store.remove("a").expect("io") && store.all().is_empty());
    }

    #[test]
    fn what_is_no_plan_is_left_alone() {
        let text = |f: &dyn Fn(&mut Kept)| {
            let mut k = kept("a");
            f(&mut k);
            serde_json::to_string(&k).expect("JSON")
        };
        assert!(parse("a", &text(&|_| ())).is_ok());
        assert!(parse("b", &text(&|_| ())).is_err());
        let newer = parse("a", r#"{"version":2,"more":1}"#);
        assert!(matches!(newer, Err(KeptError::Newer)));
        let bad: [&dyn Fn(&mut Kept); 6] = [
            &|k| k.project = "here".into(),
            &|k| k.base = Some("--upload-pack=x".into()),
            &|k| k.worktree = Some("../../etc".into()),
            &|k| k.start = Start::After("a".into()),
            &|k| k.start = Start::After("../x".into()),
            &|k| k.tasks.clear(),
        ];
        for (i, f) in bad.iter().enumerate() {
            assert!(parse("a", &text(f)).is_err(), "{i}");
        }
        for id in ["", "-a", "../a", "a/b", "a.b"] {
            assert!(!is_id(id), "{id}");
        }
    }

    #[test]
    fn old_ones_go_unless_somebody_waits_for_them() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::new(dir.path());
        for i in 0..FINISHED + 3 {
            let mut k = kept(&format!("p{i}"));
            k.stand = Stand::Finished { failed: 0 };
            store.save(&k).expect("save");
        }
        let mut k = kept("next");
        store.save(&k).expect("save");
        store.tidy();
        assert_eq!(store.all().len(), FINISHED + 1);
        // All of them wait to go, but for one.
        for old in store.all().iter().filter(|k| k.is_over()) {
            let file = store.file(&old.id);
            let text = std::fs::read_to_string(&file).expect("read");
            let was = format!("\"changed\": {}", old.changed);
            std::fs::write(&file, text.replace(&was, "\"changed\": 5")).expect("write");
        }
        k.start = Start::After("p7".into());
        store.save(&k).expect("save");
        let there = store.load("p7").is_ok();
        store.tidy();
        assert_eq!(store.all().len(), 1 + usize::from(there));
    }
}
