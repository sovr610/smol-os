// SPDX-License-Identifier: GPL-3.0-or-later
//! A project's checks (D-140): which of its tasks they are, what came of
//! them, whether a failure is new, and what is remembered of them.
//!
//! Nothing here runs a command: `termos_harness::checks` does, in the
//! sandbox. What is remembered is for exactly one state of the code
//! ([`Record::code`]): once a file is another one, it says nothing any more.

mod changed;
mod names;

use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::checkout::{Checkout as _, Own};
use crate::run::End;
use crate::snapshots::{Glance, LeftOut, Shots, Why};
use crate::{tasks, worktrees};

pub use changed::{changed_since, gone_since};
pub use names::failing;

/// One command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    /// The task's name.
    pub name: String,
    /// For a shell.
    pub command: String,
    /// Where it runs, from the checkout's top folder (empty: there).
    pub dir: PathBuf,
    /// The file in `dir` that names it, or that says what kind of project
    /// it is.
    pub from: String,
}

impl Step {
    /// What it is called among those of the whole checkout.
    pub fn label(&self) -> String {
        label(&self.name, &folder(&self.dir))
    }
}

/// `dir` as it is written down. (Its name need not be text.)
fn folder(dir: &Path) -> String {
    let dir = dir.to_string_lossy();
    if cfg!(windows) {
        dir.replace('\\', "/")
    } else {
        dir.into_owned()
    }
}

/// `test`, `test in web`: a repository can have several projects, each with
/// a `test`.
fn label(name: &str, folder: &str) -> String {
    if folder.is_empty() {
        name.to_owned()
    } else {
        format!("{name} in {folder}")
    }
}

/// The checks of a project.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Checks {
    /// After each task.
    pub each: Vec<Step>,
    /// Once, at the end.
    pub end: Vec<Step>,
    /// What there is besides, for the user.
    pub notes: Vec<String>,
}

impl Checks {
    pub fn is_empty(&self) -> bool {
        self.each.is_empty() && self.end.is_empty()
    }

    pub fn all(&self) -> impl Iterator<Item = &Step> {
        self.each.iter().chain(&self.end)
    }
}

/// The checks of the project in `project`, a folder in the checkout at
/// `top` (empty: `top` itself). Without `trusted`, only the tasks TermOS
/// works out itself (D-131).
///
/// - With a task `check`: that and the linter after each task, the tests
///   once at the end. Else the type check, the linter and the tests after
///   each task, and a build only when there is nothing else.
/// - Tasks count by these names alone. `check` never stands for `typecheck`:
///   the project's tests would be left out then.
pub fn find(top: &Path, project: &Path, trusted: bool) -> Checks {
    let mut out = Checks::default();
    let start = if project.as_os_str().is_empty() {
        top.to_owned()
    } else {
        top.join(project)
    };
    let p = match tasks::find_as(&start, trusted) {
        Ok(Some(p)) => p,
        Ok(None) => {
            out.notes
                .push("TermOS knows no project here, so there are no checks.".into());
            return out;
        }
        Err(e) => {
            out.notes.push(e);
            return out;
        }
    };
    let real = worktrees::canonical(&p.root);
    let Ok(dir) = real.strip_prefix(worktrees::canonical(top)) else {
        out.notes.push(format!(
            "The project is in {}, above this folder: check it there.",
            p.root.display()
        ));
        return out;
    };
    out.notes.extend(p.notes.iter().cloned());
    if !trusted && own_tasks(&start) {
        out.notes.push(
            "The [tasks] in its termos.toml are left out: you have not said that you trust it (`termos trust`)."
                .into(),
        );
    }
    let step = |names: &[&str]| {
        let (name, t) = names.iter().find_map(|n| p.tasks.get_key_value(*n))?;
        Some(Step {
            name: name.clone(),
            command: as_check(t),
            dir: dir.to_owned(),
            from: t.from.clone(),
        })
    };
    let lint = step(&["lint", "clippy"]);
    let test = step(TESTS);
    if let Some(check) = step(&["check"]) {
        out.each = [Some(check), lint].into_iter().flatten().collect();
        out.end = test.into_iter().collect();
    } else {
        let types = step(&["typecheck", "type-check"]);
        out.each = [types, lint, test].into_iter().flatten().collect();
        if out.each.is_empty() {
            out.each = step(&["build"]).into_iter().collect();
        }
    }
    if out.is_empty() {
        out.notes.push(format!(
            "{} has none of the tasks `check`, `typecheck`, `lint`, `test` and `build`: `[tasks]` in a termos.toml can name them.",
            if dir.as_os_str().is_empty() {
                "This project".to_owned()
            } else {
                format!("The project in {}", dir.display())
            }
        ));
    }
    out
}

/// The names of a project's tests.
const TESTS: &[&str] = &["test", "tests"];

/// Whether a `termos.toml` for the project around `dir` names tasks.
fn own_tasks(dir: &Path) -> bool {
    termos_core::project::files(dir)
        .iter()
        .filter_map(|f| f.parent())
        .any(|d| tasks::custom_tasks(d).is_ok_and(|t| t.is_some_and(|t| !t.is_empty())))
}

/// The command of `t` when it is a check. Only TermOS's own commands are
/// others then: one of the project's is as its author wrote it.
fn as_check(t: &tasks::Task) -> String {
    match (t.command.as_str(), t.from.as_str()) {
        // It ends after the first crate with a failed test. Another crate that
        // failed before as well would then look like a new failure, or a new
        // one stay unseen.
        ("cargo test", "Cargo.toml") => "cargo test --no-fail-fast".into(),
        // It builds nothing: the program tested would be the last one built,
        // whatever the code is now.
        ("ctest --test-dir build", "CMakeLists.txt") => {
            "cmake -S . -B build && cmake --build build && ctest --test-dir build".into()
        }
        // With `-q` it does not say that there are no tests.
        (c, "pom.xml") => c.replacen(" -q ", " ", 1),
        (c, _) => c.to_owned(),
    }
}

/// What came of a step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Outcome {
    Passed,
    Failed,
    /// The runner says that it found none.
    NoTests,
    TimedOut,
    Stopped,
    /// It could not run, and why: nothing is known of the code.
    NotRun(String),
}

impl Outcome {
    /// One word for it.
    pub fn word(&self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::NoTests => "no tests",
            Self::TimedOut => "timed out",
            Self::Stopped => "stopped",
            Self::NotRun(_) => "not run",
        }
    }
}

/// A step that has run, or could not.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Done {
    /// The step's name.
    pub step: String,
    /// Its folder, from the checkout's top folder (empty: there).
    #[serde(default)]
    pub dir: String,
    pub command: String,
    pub outcome: Outcome,
    /// Its exit status; `None`: a signal ended it, or it did not run.
    pub exit: Option<i32>,
    /// The failed tests ([`failing`]).
    #[serde(default)]
    pub failing: Vec<String>,
    /// `failing` has all of them.
    #[serde(default)]
    pub named: bool,
    /// The last [`TAIL`] lines of its output, masked.
    #[serde(default)]
    pub tail: Vec<String>,
    /// The run whose whole output is kept (`termos_core::runs`).
    #[serde(default)]
    pub log: Option<String>,
    pub seconds: f64,
    pub sandboxed: bool,
    /// When it failed, of its whole output without numbers and folders
    /// ([`print`]), to tell a failure without names from another one. Empty:
    /// not known.
    #[serde(default)]
    pub print: String,
}

/// The lines of an output kept with its result.
pub const TAIL: usize = 40;

impl Done {
    /// A step that did not run.
    pub fn not_run(step: &Step, why: &str) -> Self {
        Self {
            step: step.name.clone(),
            dir: folder(&step.dir),
            command: step.command.clone(),
            outcome: Outcome::NotRun(why.to_owned()),
            exit: None,
            failing: Vec::new(),
            named: false,
            tail: Vec::new(),
            log: None,
            seconds: 0.0,
            sandboxed: false,
            print: String::new(),
        }
    }

    /// As [`Step::label`].
    pub fn label(&self) -> String {
        label(&self.step, &self.dir)
    }
}

/// How the reasons for [`Outcome::NotRun`] begin that can lie in the code,
/// not in the computer: see [`judge`].
pub(crate) const MISSING: &str = "a program is missing";
const IDLE: &str = "make did nothing";
/// The folder is a link that leads out, say.
pub const NO_FOLDER: &str = "its folder is not in the checkout";

/// What the end of `step`'s command means, with all it printed.
pub fn outcome(step: &Step, end: End, text: &str) -> Outcome {
    match end {
        End::TimedOut => Outcome::TimedOut,
        End::Stopped => Outcome::Stopped,
        End::NotStarted => Outcome::NotRun("it could not be started".into()),
        End::Exited(code) if found_none(step, code, text) => Outcome::NoTests,
        End::Exited(Some(0)) if step.name != "build" && make_was_idle(text) => Outcome::NotRun(
            format!("{IDLE}: a file or folder has the name of its target"),
        ),
        End::Exited(Some(0)) => Outcome::Passed,
        End::Exited(code) => match missing(step, code, text) {
            Some(line) => Outcome::NotRun(format!("{MISSING}: {line}")),
            None => Outcome::Failed,
        },
    }
}

/// What says that a program was not there to run, when the command failed
/// for that. Not when a test has a name, or a line names an error in the
/// code: then something has run.
fn missing(step: &Step, code: Option<i32>, text: &str) -> Option<String> {
    // The shell's status for it, as those who run a script pass it on.
    static TOLD: LazyLock<Regex> = LazyLock::new(|| {
        re(concat!(
            r"(?m)^(?:g?make.*: \*\*\* .* Error 127",
            r"|error: Recipe .* exit code 127",
            r"|error Command failed with exit code 127\.",
            r"|error: script .* exited with code 127",
            r"|(?:npm (?:error|ERR!) .*|.*ELIFECYCLE.*)\b127\.?)$"
        ))
    });
    // `sh: 1: x: not found`, `zsh:1: command not found: x`, `make: x: No
    // such file or directory`, `/usr/bin/python3: No module named pytest`.
    static LINE: LazyLock<Regex> = LazyLock::new(|| {
        re(concat!(
            r"(?i)(?:: (?:command )?not found$|\bcommand not found: \S+$",
            r"|: no such file or directory$)"
        ))
    });
    // What only a shell, make or Python's own start says, and the program.
    static SURE: LazyLock<Regex> = LazyLock::new(|| {
        re(concat!(
            r"^(?:\S*sh: (?:line )?(?:\d+: )?(\S+): (?:command )?not found",
            r"|g?make(?:\[\d+\])?: ([^\s:]+): (?i:No such file or directory|Command not found)",
            r"|'([^']+)' is not recognized as an internal or external command,",
            r"|\S*python[\d.]*(?:\.exe)?: No module named (\S+))$"
        ))
    });
    // What those who run a script say around it.
    static AROUND: LazyLock<Regex> = LazyLock::new(|| {
        re(concat!(
            r"^(?:\s*|[>$] .*|operable program or batch file\.|(?:npm|yarn|pnpm|bun)\b.*",
            r"|.*ELIFECYCLE.*|\s*WARN\s.*|error (?:Command failed|script ).*|info Visit .*",
            r"|g?make.*: (?:\*\*\* .* Error \d+|(?:Entering|Leaving) directory .*)",
            r"|error: (?:script|Recipe) .*)$"
        ))
    });
    if !failing(&step.command, text).0.is_empty() || text.lines().any(in_the_code) {
        return None;
    }
    let lines: Vec<&str> = text.lines().collect();
    let sure = lines.iter().rposition(|l| SURE.is_match(l));
    let line = if code == Some(127) || TOLD.is_match(text) {
        let any = lines.iter().rfind(|l| LINE.is_match(l));
        sure.map(|i| lines[i]).or(any.copied())
    } else {
        // pnpm, Apple's make and others have a status of their own for it.
        // Then nothing else may have been printed, but the command itself.
        let at = sure?;
        let said = SURE.captures(lines[at])?;
        let program = said.iter().skip(1).flatten().next()?.as_str();
        let command = |l: &str| !l.contains("***") && l.split_whitespace().any(|w| w == program);
        let around = |l: &str| AROUND.is_match(l) || command(l);
        if !lines.iter().enumerate().all(|(i, l)| i == at || around(l)) {
            return None;
        }
        Some(lines[at])
    };
    // For one line in a window.
    let line = line.unwrap_or("exit status 127").trim();
    let line = line.replace(char::is_control, " ");
    Some(line.chars().take(200).collect())
}

/// Whether make took a file or folder with its target's name for what it has
/// to make, or those of all it depends on, and ran nothing: it, or the one it
/// started in another folder.
fn make_was_idle(text: &str) -> bool {
    static SAYS: LazyLock<Regex> = LazyLock::new(|| {
        re(r"^g?make(?:\[\d+\])?: (?:.* is up to date|Nothing to be done for .*)\.$")
    });
    // `make -C web test`, and what that says of its folder.
    static AROUND: LazyLock<Regex> = LazyLock::new(|| {
        re(concat!(
            r"^(?:(?:cd \S+ && )?(?:\S*/)?g?make(?: [^&|;<>]*)?",
            r"|g?make\[\d+\]: (?:Entering|Leaving) directory .*)?$"
        ))
    });
    text.lines().any(|l| SAYS.is_match(l))
        && text.lines().all(|l| SAYS.is_match(l) || AROUND.is_match(l))
}

/// Whether the runner says that there are no tests, or that it was told to
/// leave them out. Cargo, Go, Node, Python before 3.12 and others succeed
/// then, some fail ([`failed_for_none`]). Only for a project's tests: another
/// task does more than those.
fn found_none(step: &Step, code: Option<i32>, text: &str) -> bool {
    // Deno's says from which file.
    static CARGO: LazyLock<Regex> =
        LazyLock::new(|| re(r"(?m)^running (\d+) tests?(?: from .*)?$"));
    static NEXTEST: LazyLock<Regex> =
        LazyLock::new(|| re(r"(?m)^\s*Summary \[.*\] +(\d+)(?:/\d+)? tests? run: "));
    static NODE: LazyLock<Regex> = LazyLock::new(|| re(r"(?m)^(?:# |ℹ )tests (\d+)$"));
    static GO: LazyLock<Regex> = LazyLock::new(|| re(r"(?m)^(?:\?   |ok  )\t\S+\t(.*)$"));
    static GRADLE: LazyLock<Regex> = LazyLock::new(|| re(r"(?m)^> Task \S*:test\b ?(.*)$"));
    static TAP: LazyLock<Regex> = LazyLock::new(|| re(r"(?m)^1\.\.(\d+)\b"));
    // Python's `Ran 0 tests in 0.000s` and Bun's `Ran 0 tests across 1 file.`
    static RAN: LazyLock<Regex> = LazyLock::new(|| re(r"(?m)^Ran (\d+) tests? (?:in|across) "));
    // CTest, Maven, .NET, Jest and Vitest when they are to pass without any,
    // Mocha, RSpec and PHPUnit.
    static OTHERS: LazyLock<Regex> = LazyLock::new(|| {
        re(concat!(
            r"(?m)^(?:No tests were found!!!$|\[INFO\] (?:No tests to run|Tests are skipped)\.$",
            r"|No test is available in |No tests? (?:files? )?found, exiting with code 0$",
            r"|\s*0 passing\b|0 examples, 0 failures|No tests executed!$)"
        ))
    });
    // .NET's are `Passed:     3` and `succeeded: 3`, PHPUnit's `OK (3 tests, `.
    static SOME: LazyLock<Regex> = LazyLock::new(|| {
        re(concat!(
            r"(?m)\b[1-9]\d* (?:passed|passing|pass)\b|^(?:# |ℹ )pass [1-9]",
            r"|\b[1-9]\d* examples?, 0 failures|^OK \([1-9]\d* tests?, ",
            r"|\bTests run: [1-9]|tests failed out of [1-9]",
            r"|\b(?:Passed|succeeded): +[1-9]"
        ))
    });
    if !TESTS.contains(&step.name.as_str()) {
        return false;
    }
    if code != Some(0) {
        return code.is_some_and(|c| failed_for_none(step, c, text));
    }
    if SOME.is_match(text) {
        return false;
    }
    // Each of those that say something says none.
    let each = |of: &Regex, none: fn(&str) -> bool| {
        let mut all = of.captures_iter(text).map(|c| none(&c[1])).peekable();
        all.peek().is_some().then(|| all.all(|none| none))
    };
    let said = [
        each(&CARGO, |n| n == "0"),
        each(&NEXTEST, |n| n == "0"),
        each(&NODE, |n| n == "0"),
        // `[no test files]`, `[no tests to run]`
        each(&GO, |s| s.contains("[no test")),
        each(&GRADLE, |s| s == "NO-SOURCE" || s == "SKIPPED"),
        each(&TAP, |n| n == "0"),
        each(&RAN, |n| n == "0"),
        OTHERS.is_match(text).then_some(true),
    ];
    said.contains(&Some(true)) && !said.contains(&Some(false))
}

/// Whether the command failed, with `code`, for nothing but that there are no
/// tests. As a failure that is taken for this would be no failure any more,
/// nothing else may look wrong.
fn failed_for_none(step: &Step, code: i32, text: &str) -> bool {
    static PYTHON: LazyLock<Regex> =
        LazyLock::new(|| re(r"(?m)^(?:=+ no tests ran in |no tests ran in |NO TESTS RAN$)"));
    // pytest and unittest exit with 5; make and just say so of what they ran.
    static FIVE: LazyLock<Regex> =
        LazyLock::new(|| re(r"(?m)^(?:g?make.*: \*\*\* .* Error 5|error: Recipe .* exit code 5)$"));
    static OTHERS: LazyLock<Regex> = LazyLock::new(|| {
        re(concat!(
            r"no packages to test$|No tests found, exiting with code 1",
            r"|No test files found, exiting with code 1|Error: No test files found",
            r"|^error: (?:0 test files matching |No test modules found$|no tests to run$)",
            r"|^No tests found!$"
        ))
    });
    // What says only that the runner failed, and for each package again.
    static AROUND: LazyLock<Regex> = LazyLock::new(|| {
        re(
            r"^(?:npm (?:error|ERR!)|g?make.*: \*\*\* |error Command failed|error: (?:script|Recipe) )|ELIFECYCLE",
        )
    });
    static SCRIPT: LazyLock<Regex> =
        LazyLock::new(|| re(r"(?m)^npm (?:error|ERR!) Lifecycle script "));
    static ERROR: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)\berrors?\b"));
    if !failing(&step.command, text).0.is_empty() {
        return false;
    }
    let mut words = step.command.split_whitespace();
    if code == 5 && words.any(|w| w == "pytest" || w == "unittest") {
        return true;
    }
    if PYTHON.is_match(text) {
        return code == 5 || FIVE.is_match(text);
    }
    let said = text.lines().filter(|l| OTHERS.is_match(l)).count();
    let wrong = |l: &str| ERROR.is_match(l) && !OTHERS.is_match(l) && !AROUND.is_match(l);
    said > 0 && SCRIPT.find_iter(text).count() <= said && !text.lines().any(wrong)
}

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("a valid built-in pattern")
}

/// What a result means for the one who changed the code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Passed,
    /// Its change broke something. `new`: the tests that fail since then
    /// (none when the runner does not name them); `before`: those that
    /// failed already, or, with no `new`, fail no more by name because the
    /// tests do not get that far now.
    Failed {
        new: Vec<String>,
        before: Vec<String>,
    },
    /// It failed in the same way before the change.
    FailedBefore,
    /// It could not run, and why: no fault of the change, and no pass.
    NotRun(String),
    NoTests,
}

/// Compares `now` with the same check before the change (`base`; `None`: it
/// did not run then), and decides alone what counts against the change. Where
/// it is not clear, the change has broken it: that costs its author another
/// look, the other way round nobody hears of it.
///
/// After a pass whatever keeps the check from passing is the change's: a
/// test that hangs, tests that are gone, a program or a package that is not
/// there. Without one, such a check says nothing of the change.
pub fn judge(base: Option<&Done>, now: &Done) -> Verdict {
    // Another command says nothing about this one.
    let base = base.filter(|b| b.command == now.command);
    let passed = base.is_some_and(|b| b.outcome == Outcome::Passed);
    let broken = || Verdict::Failed {
        new: now.failing.clone(),
        before: Vec::new(),
    };
    match &now.outcome {
        Outcome::Passed => return Verdict::Passed,
        Outcome::Stopped => return Verdict::NotRun("it was stopped".into()),
        // That there is no sandbox is not for the one who wrote the code.
        Outcome::NotRun(why)
            if !passed
                || ![MISSING, IDLE, NO_FOLDER]
                    .iter()
                    .any(|w| why.starts_with(w)) =>
        {
            return Verdict::NotRun(why.clone());
        }
        Outcome::NoTests if !passed => return Verdict::NoTests,
        Outcome::TimedOut if !passed => {
            return Verdict::NotRun(format!("it took longer than {}", length(now.seconds)));
        }
        Outcome::NotRun(_) | Outcome::NoTests | Outcome::TimedOut => return broken(),
        Outcome::Failed => {}
    }
    let Some(base) = base.filter(|b| b.outcome == Outcome::Failed) else {
        if !passed
            && now.failing.is_empty()
            && let Some(line) = network(&now.tail)
        {
            return Verdict::NotRun(format!("it needs the network, which it has not: {line}"));
        }
        return broken();
    };
    let offline = |d: &Done| d.failing.is_empty() && network(&d.tail).is_some();
    if offline(base) && offline(now) {
        return Verdict::NotRun("it needs the network, as it did before the change".into());
    }
    let same = !now.print.is_empty() && now.print == base.print;
    let known: BTreeSet<&String> = base.failing.iter().collect();
    let (before, new): (Vec<String>, Vec<String>) =
        now.failing.iter().cloned().partition(|n| known.contains(n));
    match (known.is_empty(), now.failing.is_empty()) {
        // The tests ran before and do not now: the build is broken.
        (false, true) => Verdict::Failed {
            new,
            before: base.failing.clone(),
        },
        (false, false) if new.is_empty() && (now.named || same) => Verdict::FailedBefore,
        (true, true) if same => Verdict::FailedBefore,
        _ => Verdict::Failed { new, before },
    }
}

/// `15 minutes`, `40 seconds`
fn length(seconds: f64) -> String {
    let s = Duration::try_from_secs_f64(seconds)
        .unwrap_or_default()
        .as_secs();
    match s {
        0..=1 => "1 second".into(),
        2..60 => format!("{s} seconds"),
        60..120 => "1 minute".into(),
        _ => format!("{} minutes", s / 60),
    }
}

/// Whether a line names an error at a place in the code: `a.ts(3,5): error
/// TS1`, `a.c:3:5: error: `, ` --> a.rs:3:5`, and eslint's `  3:5  error  `.
fn in_the_code(line: &str) -> bool {
    static PLACE: LazyLock<Regex> = LazyLock::new(|| {
        re(concat!(
            r"(?i)^\s*(?:--> \S+:\d+:\d+$|\d+:\d+\s+error\s",
            r"|\S+(?::\d+(?::\d+)?|\(\d+,\d+\)):?(?: -)? error\b)"
        ))
    });
    PLACE.is_match(line)
}

/// The first line that says there is no network, as cargo, npm, git, uv, Go
/// and Java do. `None` when another one names an error in the code: many
/// tools only ask for news, and go on without.
pub(crate) fn network(lines: &[String]) -> Option<&str> {
    const SAYS: &[&str] = &[
        "could not resolve host",
        "eai_again",
        "temporary failure in name resolution",
        "name or service not known",
        "network is unreachable",
        "enetunreach",
        "failed to lookup address information",
        "nodename nor servname provided",
        "java.net.unknownhostexception",
    ];
    let says = |l: &str| {
        let l = l.to_lowercase();
        SAYS.iter().any(|s| l.contains(s))
    };
    let first = lines.iter().map(|l| l.trim()).find(|l| says(l))?;
    let other = lines.iter().any(|l| in_the_code(l) && !says(l));
    (!other).then_some(first)
}

/// A print of an output that stays the same when only numbers (lines,
/// times), folders above the checkout and the order of the lines are others.
/// What cargo says of its own progress does not count: it is not there when
/// nothing has to be built again.
pub fn print(text: &str) -> String {
    use sha2::Digest as _;
    const PROGRESS: &[&str] = &[
        "Compiling ",
        "Checking ",
        "Finished ",
        "Blocking ",
        "Downloading ",
        "Downloaded ",
        "Fresh ",
        "Running ",
        "Updating ",
        "Locking ",
    ];
    // `(/home/me/proj/src/a.rs:3` → `(a.rs:3`; the folders of one checkout
    // are not those of another.
    static FOLDERS: LazyLock<Regex> = LazyLock::new(|| {
        re(r#"(^|[\s"'`(\[<=:,])(?:[A-Za-z]:)?[/\\](?:[^\s"'`()\[\]<>:,/\\]*[/\\])*"#)
    });
    static HASHES: LazyLock<Regex> = LazyLock::new(|| re(r"\b[0-9a-f]{8,}\b"));
    // Not those in a name (`x1`, `TS2322`): it is another one with another
    // number.
    static NUMBERS: LazyLock<Regex> = LazyLock::new(|| {
        re(concat!(
            r"\b(?:\d{4}-\d\d-\d\dT[\d:.]+Z?|0x[0-9a-f]+",
            r"|\d+(?:\.\d+)*(?:\s?(?:ns|µs|ms|s|sec|seconds?|m|min|minutes?)\b)?)"
        ))
    });
    let mut lines: Vec<String> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !PROGRESS.iter().any(|p| l.starts_with(p)))
        .map(|l| {
            let l = FOLDERS.replace_all(l, "$1");
            let l = HASHES.replace_all(&l, "#");
            NUMBERS.replace_all(&l, "#").into_owned()
        })
        .collect();
    lines.sort_unstable();
    let mut hash = sha2::Sha256::new();
    for l in &lines {
        hash.update((l.len() as u64).to_le_bytes());
        hash.update(l.as_bytes());
    }
    hex(&hash.finalize(), 16)
}

fn hex(bytes: &[u8], digits: usize) -> String {
    let all: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    all[..digits.min(all.len())].to_owned()
}

/// Which state of the code is in the checkout whose top folder is `top`, and
/// the files in it whose changes this does not see. `None` without git: nobody could
/// tell what a result was for. Nothing is left in the repository.
pub fn code_of(state_dir: &Path, top: &Path) -> Option<(String, Vec<String>)> {
    code_with(state_dir, top, &mut Glance::new())
}

/// [`code_of`], quick for the next time with the same `glance`.
pub fn code_with(
    state_dir: &Path,
    top: &Path,
    glance: &mut Glance,
) -> Option<(String, Vec<String>)> {
    let own = Own::find(top).ok()?;
    if !worktrees::same_path(own.path(), top) {
        return None;
    }
    let shots = Shots::open(state_dir, &own).ok()?;
    let name = |l: &LeftOut| match l.why {
        Why::New => "new files".to_owned(),
        _ => l.path.clone(),
    };
    match shots.glance(glance) {
        Ok(shot) => Some((shot.id(), shot.left_out.iter().map(name).collect())),
        Err(e) => {
            tracing::warn!("no look at the files of {}: {e}", top.display());
            None
        }
    }
}

/// What a comparison with the code before the work said of a check that
/// failed ([`judge`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Compared {
    /// The check: [`Done::step`] of one in the same record.
    pub step: String,
    /// The tests that fail since the work, and those that did before it.
    #[serde(default)]
    pub new: Vec<String>,
    #[serde(default)]
    pub before: Vec<String>,
    /// All of it failed before, in the same way ([`Verdict::FailedBefore`]).
    #[serde(default)]
    pub old: bool,
}

/// The checks of one state of a checkout.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Record {
    /// Which state (`snapshots::Shot::id`).
    pub code: String,
    /// The commit it is based on.
    pub commit: String,
    /// When they ended (Unix milliseconds).
    pub at: i64,
    /// Who had them run: `you`, `harness:<plan>`.
    pub by: String,
    /// A check itself is another one than where the work began
    /// ([`changed_since`], [`gone_since`]).
    #[serde(default)]
    pub changed_check: bool,
    pub steps: Vec<Done>,
    /// The checks that were left for the end ([`Checks::end`]), by their
    /// [`Step::label`].
    #[serde(default)]
    pub later: Vec<String>,
    /// Of the failed ones, where the state before was looked at.
    #[serde(default)]
    pub compared: Vec<Compared>,
    /// Files whose changes the id does not see, for the user.
    #[serde(default)]
    pub left_out: Vec<String>,
}

impl Record {
    /// Whether every step passed, and there was one.
    pub fn passed(&self) -> bool {
        passed(&self.steps)
    }

    /// What was compared of `done`, one of its steps.
    pub fn compared(&self, done: &Done) -> Option<&Compared> {
        let label = done.label();
        self.compared.iter().find(|c| c.step == label)
    }

    /// Whether the result of `done`, one of its steps, says something of the
    /// code. That a program is missing does when it was there before the work.
    fn says(&self, done: &Done) -> bool {
        !matches!(done.outcome, Outcome::Stopped | Outcome::NotRun(_))
            || self.compared(done).is_some()
    }

    /// This one with what `next`, a later run on the same code, says. That
    /// can be about less: a run without the tests, of another project in the
    /// checkout, or one that was stopped takes no result away.
    fn and(mut self, mut next: Self) -> Self {
        // Whether it is of `next`, whether it says something, and the result.
        let mut steps: Vec<(bool, bool, Done)> = self
            .steps
            .iter()
            .map(|d| (false, self.says(d), d.clone()))
            .collect();
        for d in &next.steps {
            let (says, label) = (next.says(d), d.label());
            let Some(step) = steps.iter_mut().find(|(.., was)| was.label() == label) else {
                steps.push((true, says, d.clone()));
                continue;
            };
            let (_, said, was) = &*step;
            if *said && !says {
                continue;
            }
            // What a comparison said is about that failure, not another one.
            if (&d.outcome, &d.failing) != (&was.outcome, &was.failing) {
                self.compared.retain(|c| c.step != label);
            }
            *step = (true, says, d.clone());
        }
        let told = |new: bool| steps.iter().any(|(n, says, _)| *n == new && *says);
        let (old, new) = (told(false), told(true));
        next.changed_check = (new && next.changed_check) || (old && self.changed_check);
        if old && !new {
            (next.at, next.by, next.commit) = (self.at, self.by, self.commit);
        }
        next.steps = steps.into_iter().map(|(.., d)| d).collect();
        for c in self.compared {
            if next.compared.iter().all(|n| n.step != c.step) {
                next.compared.push(c);
            }
        }
        next.later.extend(self.later);
        next.later.sort();
        next.later.dedup();
        next.later
            .retain(|l| next.steps.iter().all(|d| d.label() != *l));
        next
    }
}

/// See [`Record::passed`]. Tests that are not there have not passed, however
/// the linter did.
pub fn passed(steps: &[Done]) -> bool {
    !steps.is_empty() && steps.iter().all(|d| d.outcome == Outcome::Passed)
}

/// The records of one checkout, in `<state>/checks`.
#[derive(Debug, Clone)]
pub struct Records {
    file: PathBuf,
    top: PathBuf,
}

/// The states of a checkout that records are kept of.
const KEPT: usize = 50;
/// A file of records larger than this is not TermOS's.
const MAX_RECORDS: u64 = 16 * 1024 * 1024;

#[derive(Debug, Default, Serialize, Deserialize)]
struct OnDisk {
    /// Which checkout, for whoever looks into the file.
    #[serde(default)]
    checkout: String,
    /// The latest last, one for each state of the code.
    #[serde(default)]
    records: Vec<Record>,
}

/// Checks are running in the checkout, for as long as this is there: also
/// after a crash nobody has to clean up.
#[derive(Debug)]
pub struct Running {
    held: std::fs::File,
}

impl Drop for Running {
    fn drop(&mut self) {
        // Closing it is not enough: a program that another thread is just
        // starting has a copy until it runs, and would hold the lock on.
        let _ = self.held.unlock();
    }
}

impl Records {
    /// Of the checkout whose top folder is `top`.
    pub fn new(state_dir: &Path, top: &Path) -> Self {
        use sha2::Digest as _;
        let top = worktrees::canonical(top);
        let id = hex(
            &sha2::Sha256::digest(top.as_os_str().as_encoded_bytes()),
            16,
        );
        Self {
            file: state_dir.join("checks").join(format!("{id}.json")),
            top,
        }
    }

    /// All of them, one for each state of the code, the latest last. A file
    /// that cannot be read has none.
    pub fn list(&self) -> Vec<Record> {
        let small = std::fs::metadata(&self.file).is_ok_and(|m| m.len() <= MAX_RECORDS);
        small
            .then(|| std::fs::read(&self.file).ok())
            .flatten()
            .and_then(|b| serde_json::from_slice::<OnDisk>(&b).ok())
            .map(|d| d.records)
            .unwrap_or_default()
    }

    pub fn latest(&self) -> Option<Record> {
        self.list().pop()
    }

    /// What is known of exactly this code: of each check in each folder the
    /// last result that says something.
    pub fn for_code(&self, code: &str) -> Option<Record> {
        let mut all = self.list();
        all.retain(|r| !code.is_empty() && r.code == code);
        all.pop()
    }

    /// Keeps a record, together with what is known of the same code already.
    /// Not one that does not say of which code it is: it would be taken for a
    /// pass of whatever is there now.
    pub fn put(&self, mut record: Record) -> io::Result<()> {
        if record.code.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a record of checks without the code they were for",
            ));
        }
        let dir = self.file.parent().unwrap_or(Path::new("."));
        termos_core::paths::ensure_private_dir(dir)?;
        // In a checkout with several projects a name alone says too little.
        for c in &mut record.compared {
            if let Some(d) = record.steps.iter().find(|d| d.step == c.step) {
                c.step = d.label();
            }
        }
        let mut all = OnDisk {
            checkout: self.top.display().to_string(),
            records: self.list(),
        };
        let same = all.records.iter().position(|r| r.code == record.code);
        let before = same.map(|i| all.records.remove(i));
        all.records.push(match before {
            Some(b) => b.and(record),
            None => record,
        });
        let extra = all.records.len().saturating_sub(KEPT);
        all.records.drain(..extra);
        let mut body = serde_json::to_vec_pretty(&all)?;
        // Larger, it would not be read again. Outputs can have long lines.
        while body.len() as u64 > MAX_RECORDS && all.records.len() > 1 {
            all.records.drain(..all.records.len() / 2);
            body = serde_json::to_vec_pretty(&all)?;
        }
        // Whole or not at all.
        let tmp = self
            .file
            .with_extension(format!("{}.tmp", std::process::id()));
        std::fs::write(&tmp, body)?;
        std::fs::rename(&tmp, &self.file)
    }

    fn lock_file(&self) -> PathBuf {
        self.file.with_extension("lock")
    }

    /// Says that checks run in this checkout now; `None` when some do
    /// already.
    pub fn begin(&self) -> io::Result<Option<Running>> {
        let file = self.lock_file();
        termos_core::paths::ensure_private_dir(file.parent().unwrap_or(Path::new(".")))?;
        let held = std::fs::File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&file)?;
        // Again for a moment: [`Records::running`] may be looking.
        for _ in 0..20 {
            match held.try_lock() {
                Ok(()) => {
                    // Since when, for those who look.
                    held.set_modified(std::time::SystemTime::now())?;
                    return Ok(Some(Running { held }));
                }
                Err(std::fs::TryLockError::WouldBlock) => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(std::fs::TryLockError::Error(e)) => return Err(e),
            }
        }
        Ok(None)
    }

    /// Since when checks run in this checkout (Unix milliseconds).
    pub fn running(&self) -> Option<i64> {
        let file = std::fs::File::open(self.lock_file()).ok()?;
        match file.try_lock_shared() {
            Err(std::fs::TryLockError::WouldBlock) => {}
            Ok(()) => {
                // As in [`Running`]'s end.
                let _ = file.unlock();
                return None;
            }
            Err(std::fs::TryLockError::Error(_)) => return None,
        }
        let since = file.metadata().ok()?.modified().ok()?;
        let since = since.duration_since(std::time::UNIX_EPOCH).ok()?;
        i64::try_from(since.as_millis()).ok()
    }
}

#[cfg(test)]
mod tests;
