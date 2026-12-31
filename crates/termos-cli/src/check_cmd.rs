// SPDX-License-Identifier: GPL-3.0-or-later
//! `termos check`: the project's own checks, run by TermOS (D-140), from a
//! shell or the review window.
//!
//! What they run is the project's code, with whatever an agent has just
//! written. So they run in the sandbox; where there is none, only after the
//! user's yes. What came of them is kept for exactly the code they ran on.

use std::io::{IsTerminal as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use serde_json::json;
use termos_ai::sandbox::{self, Capabilities};
use termos_core::paths::Paths;
use termos_core::trust::visible;
use termos_devkit::checkout::{self, Checkout as _, Own};
use termos_devkit::checks::{self, Checks, Done, Outcome, Record, Records, Step};
use termos_devkit::snapshots::Glance;
use termos_devkit::trust;
use termos_devkit::worktrees::{self, Store, Worktree};
use termos_harness::checks::{self as runner, Cache, Live, Policy, Said, Without};

/// Not all of it could be checked, or there was nothing to check.
const NOTHING: u8 = 3;
/// The failed tests listed for one check.
const LISTED: usize = 20;

#[derive(Debug, clap::Args)]
pub(crate) struct CheckArgs {
    /// The project, or a folder in it; default: this one.
    folder: Option<PathBuf>,
    /// Also what the harness runs only once, at the end of a plan: the tests
    /// of a project that has a `check` task.
    #[arg(long)]
    all: bool,
    /// Print one JSON object with the results; the rest goes to standard
    /// error, and nothing is asked.
    #[arg(long)]
    json: bool,
    /// Run them without the sandbox, this time: as you, with your files,
    /// keys and network.
    #[arg(long)]
    no_sandbox: bool,
    /// Wait for Enter when it ends (TermOS's windows).
    #[arg(long, hide = true)]
    pub(crate) wait: bool,
}

/// Exits with 0 when all passed, 1 when one failed, else [`NOTHING`]: also
/// for a mistake, which is no failed check.
pub(crate) fn check_command(
    args: &CheckArgs,
    paths: &Paths,
    config_path: &Path,
) -> anyhow::Result<ExitCode> {
    // In its window the run is a command of its own, as `termos task` has
    // it: so TermOS knows whether it is still under way (D-141).
    let mark = |m: &str| {
        if args.wait {
            Say { json: args.json }.raw(format!("\x1b]{m}\x07").as_bytes());
        }
    };
    for m in ["133;A", "133;B", "633;E;termos check", "133;C"] {
        mark(m);
    }
    let code = match checked(args, paths, config_path) {
        Ok(done) => status(&done),
        Err(e) => {
            eprintln!("termos: {e:#}");
            NOTHING
        }
    };
    mark(&format!("133;D;{code}"));
    mark("133;A");
    Ok(ExitCode::from(code))
}

fn status(done: &[Done]) -> u8 {
    if done.iter().any(|d| d.outcome == Outcome::Failed) {
        1
    } else if checks::passed(done) {
        0
    } else {
        NOTHING
    }
}

/// What is said to the user: not on standard output when that is JSON.
#[derive(Clone, Copy)]
struct Say {
    json: bool,
}

impl Say {
    fn line(self, text: &str) {
        self.raw(format!("{text}\n").as_bytes());
    }

    /// Nobody may be reading any more; the checks go on all the same.
    fn raw(self, bytes: &[u8]) {
        let _ = if self.json {
            std::io::stderr().write_all(bytes)
        } else {
            let mut out = std::io::stdout();
            out.write_all(bytes).and_then(|()| out.flush())
        };
    }
}

fn checked(args: &CheckArgs, paths: &Paths, config_path: &Path) -> anyhow::Result<Vec<Done>> {
    let say = Say { json: args.json };
    let cwd = std::env::current_dir().context("cannot read this folder")?;
    let dir = args.folder.as_ref().map_or(cwd.clone(), |f| cwd.join(f));
    let dir = termos_core::paths::plain(
        dir.canonicalize()
            .with_context(|| format!("cannot open {}", dir.display()))?,
    );
    let config = crate::agents::load_config(config_path)?;
    let top = top_of(&dir);
    let project = dir.strip_prefix(&top).unwrap_or(Path::new(""));
    let (found, trusted) = settled(args, paths, &top, project)?;
    let mut steps = found.each.clone();
    let mut later = Vec::new();
    if args.all || steps.is_empty() {
        steps.extend(found.end.iter().cloned());
    } else {
        later.clone_from(&found.end);
    }
    for n in &found.notes {
        // It can quote a line of the project's files.
        say.line(&visible(n));
    }
    let mut report = Report::default();
    // Only where the steps' folders are those of the repository.
    let own = Own::find(&top).ok();
    let own = own.filter(|o| worktrees::same_path(o.path(), &top));
    let made = Store::new(&paths.data_dir, &config.worktrees).containing(&top);
    if let Some(own) = &own
        && let Some((commit, whence)) = start(own, made.as_ref())
    {
        report.whence = whence;
        report.changed = checks::changed_since(own, &commit, &steps);
        let gone = checks::gone_since(own, &commit, project, trusted, &found);
        report.changed.extend(gone);
        report.changed.sort();
        report.changed.dedup();
    }
    let mut done = Vec::new();
    if !steps.is_empty() {
        let helper = std::env::current_exe().ok();
        let caps = sandbox::probe(helper.as_deref());
        let without = without(args, paths, &dir, &steps, caps)?;
        let records = Records::new(&paths.state_dir, &top);
        let Some(_running) = records.begin().context("cannot say that checks run here")? else {
            anyhow::bail!("{}", already(&records, &top));
        };
        introduce(say, &dir, &steps, without, caps, records.latest().is_none());
        // The second look is quick for the first one.
        let mut glance = Glance::new();
        let before = checks::code_with(&paths.state_dir, &top, &mut glance);
        let cache = Cache::new(&paths.state_dir).context("no folder for the caches")?;
        let limit = Duration::from_secs(config.harness.check_minutes.max(1) * 60);
        let policy = Policy {
            without,
            helper,
            env: made.map(|w| w.env()).unwrap_or_default(),
            hide: config.record.folder(config_path).into_iter().collect(),
            ..Policy::new(&dir, Some(&paths.data_dir), &paths.state_dir, &cache, limit)
        };
        done = run(&top, &steps, &policy, say)?;
        let after = checks::code_with(&paths.state_dir, &top, &mut glance);
        let unclear = same_code(before.as_ref(), after.as_ref());
        match (before, unclear) {
            (Some((code, left_out)), None) => {
                report.code = Some(code.clone());
                report.left_out.clone_from(&left_out);
                records
                    .put(Record {
                        code,
                        commit: head(&top).unwrap_or_default(),
                        at: jiff::Timestamp::now().as_millisecond(),
                        by: "you".into(),
                        changed_check: !report.changed.is_empty(),
                        steps: done.clone(),
                        later: later.iter().map(Step::label).collect(),
                        left_out,
                        compared: Vec::new(),
                    })
                    .context("cannot keep the result")?;
            }
            (_, why) => report.unclear = why,
        }
    }
    report.notes = found.notes;
    report.later = later.into_iter().map(|s| s.name).collect();
    conclude(say, &report, &done);
    if args.json {
        println!("{:#}", report.json(&dir, &done));
    }
    Ok(done)
}

/// The commit that says what the checks were before the work in `at`, and
/// where that is, in words: where the worktree `made` started, or this branch
/// left the one it goes to. The last commit can be the agent's own. `None`
/// before the first one.
fn start(at: &Own, made: Option<&Worktree>) -> Option<(String, String)> {
    let last = head(at.path())?;
    if let Some(w) = made.filter(|w| !w.base_commit.is_empty()) {
        return Some((w.base_commit.clone(), "when this worktree was made".into()));
    }
    let branch = worktrees::current_branch_at(at.path());
    let left = checkout::base_of(at, branch.as_deref()).and_then(|b| {
        let id = worktrees::git(at.path(), &["merge-base", "HEAD", &b, "--"]).ok()?;
        Some((id.trim().to_owned(), b))
    });
    Some(match left {
        Some((id, b)) if id != last => (id, format!("where this branch left {b}")),
        _ => (last, "in the last commit".into()),
    })
}

/// What to say when checks run in the checkout of `dir` already.
pub(crate) fn running(paths: &Paths, dir: &Path) -> Option<String> {
    let top = top_of(dir);
    let records = Records::new(&paths.state_dir, &top);
    records.running().map(|_| already(&records, &top))
}

fn already(records: &Records, top: &Path) -> String {
    let since = records.running().map(clock).unwrap_or_default();
    format!(
        "checks run already{since} in {}",
        visible(&top.display().to_string())
    )
}

/// The top folder of the checkout `dir` is in; without git, the project's.
/// So too where git keeps the user's whole home folder: the checks may
/// change what is in the checkout.
fn top_of(dir: &Path) -> PathBuf {
    let home = crate::coding_agents::home().map(|h| worktrees::canonical(&h));
    termos_core::project::repository(dir)
        .filter(|top| !home.is_some_and(|h| h.starts_with(worktrees::canonical(top))))
        .or_else(|| Some(termos_devkit::tasks::find(dir).ok()??.root))
        .filter(|top| dir.starts_with(top))
        .unwrap_or_else(|| dir.to_owned())
}

/// The checks, and whether the project's own `[tasks]` count. That is asked
/// only where it makes a difference.
fn settled(
    args: &CheckArgs,
    paths: &Paths,
    top: &Path,
    project: &Path,
) -> anyhow::Result<(Checks, bool)> {
    let dir = top.join(project);
    let all = checks::find(top, project, true);
    let known = checks::find(top, project, false);
    if all.each == known.each && all.end == known.end {
        return Ok((all, true));
    }
    // Where nobody can answer, the notes say what is left out.
    let trusted = if args.json || !std::io::stdin().is_terminal() {
        trust::check(Some(&paths.data_dir), &dir).allowed()
    } else {
        crate::trust_cmd::settle(paths, &dir, false)?
    };
    Ok((if trusted { all } else { known }, trusted))
}

/// Whether they may run without a sandbox: where there is none, the user is
/// asked, once for each project.
fn without(
    args: &CheckArgs,
    paths: &Paths,
    dir: &Path,
    steps: &[Step],
    caps: &Capabilities,
) -> anyhow::Result<Without> {
    if args.no_sandbox {
        return Ok(Without::Always);
    }
    let Some(missing) = caps.missing() else {
        return Ok(Without::Never);
    };
    let answer = trust::unsandboxed_checks(Some(&paths.data_dir), dir);
    if answer.allowed() {
        return Ok(Without::WhereNone);
    }
    if !answer.unanswered() || args.json || !std::io::stdin().is_terminal() {
        eprintln!(
            "termos: nothing runs: there is no sandbox here ({missing}). `--no-sandbox` runs them without one, this time{}",
            if answer.unanswered() {
                "; in a terminal `termos check` asks"
            } else {
                "; after `termos trust --forget` TermOS asks again"
            }
        );
        return Ok(Without::Never);
    }
    let commands: Vec<String> = steps
        .iter()
        .map(|s| format!("`{}`", visible(&s.command)))
        .collect();
    println!("There is no sandbox here: {missing}.");
    println!(
        "The checks of {} ({}) run its code, also tests an agent has just written, as you: with your files, keys and network.",
        answer.repo.display(),
        commands.join(", ")
    );
    let yes = crate::trust_cmd::ask("Run them without a sandbox, here and from now on?")?;
    answer
        .save(&paths.data_dir, yes)
        .context("cannot keep the answer")?;
    Ok(if yes {
        Without::WhereNone
    } else {
        Without::Never
    })
}

/// What will run and what it may do, before it does.
fn introduce(
    say: Say,
    dir: &Path,
    steps: &[Step],
    without: Without,
    caps: &Capabilities,
    first: bool,
) {
    let names: Vec<&str> = steps.iter().map(|s| s.name.as_str()).collect();
    say.line(&format!(
        "termos: checking {}: {}",
        visible(&dir.display().to_string()),
        names.join(", ")
    ));
    if without == Without::Always || caps.missing().is_some() {
        if without != Without::Never {
            say.line("termos: without a sandbox: as you, with your files, keys and network");
        }
        return;
    }
    say.line(if caps.appcontainer {
        // There is one container, and what it was given stays.
        "termos: in the sandbox: they write in this checkout and in projects where an agent or checks ran before, and have no internet"
    } else {
        "termos: in the sandbox: they write in this checkout only, and have no internet"
    });
    if first {
        say.line(
            "termos: they can change files here that git ignores too (a .env, a local database)",
        );
    }
}

fn head(top: &Path) -> Option<String> {
    let id = worktrees::git(top, &["rev-parse", "--verify", "-q", "HEAD"]).ok()?;
    Some(id.trim().to_owned())
}

/// ` (since 14:32)`
fn clock(at: i64) -> String {
    jiff::Timestamp::from_millisecond(at)
        .map(|t| t.to_zoned_datetime(jiff::tz::TimeZone::system()))
        .map(|t| format!(" (since {})", t.strftime("%H:%M")))
        .unwrap_or_default()
}

/// Why the result says nothing about the code there is now, if so.
fn same_code<T: PartialEq>(before: Option<&T>, after: Option<&T>) -> Option<&'static str> {
    match (before, after) {
        (None, _) | (_, None) => Some("TermOS cannot tell which code this was"),
        // The checks themselves, an agent or the user.
        (Some(b), Some(a)) if a != b => Some("files here changed while they ran"),
        _ => None,
    }
}

/// Runs them, with their output as it comes. Ctrl-C, a closed window and a
/// request to end stop them, with all they started.
fn run(top: &Path, steps: &[Step], policy: &Policy, say: Say) -> anyhow::Result<Vec<Done>> {
    let state = policy.state_dir.clone();
    let live: Live = Arc::new(move |said| match said {
        Said::Begins(s) => say.line(&format!("\n▶ {}", visible(&s.command))),
        Said::Output(_, line) => say.raw(line),
        Said::Ended(d) => say.line(&ended(d, &state)),
    });
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("cannot run them")?;
    Ok(rt.block_on(async {
        let (tx, stop) = tokio::sync::watch::channel(false);
        let work = runner::run(top, steps, policy, stop, Some(live));
        tokio::pin!(work);
        let mut stopping = false;
        loop {
            tokio::select! {
                done = &mut work => break done,
                asked = crate::harness_cmd::asked_to_stop(), if !stopping => {
                    // Else nobody can ask, and it is no use to listen on.
                    stopping = true;
                    if asked {
                        say.line("\ntermos: stopping…");
                        let _ = tx.send(true);
                    }
                }
            }
        }
    }))
}

/// One check's result in a few lines.
fn ended(d: &Done, state_dir: &Path) -> String {
    let took = format!("({:.1} s)", d.seconds);
    let mut out = match &d.outcome {
        Outcome::Passed => format!("✓ {} passed {took}", d.step),
        Outcome::Failed => match d.exit {
            Some(c) => format!("✗ {} failed: exit status {c} {took}", d.step),
            None => format!("✗ {} failed: a signal ended it {took}", d.step),
        },
        Outcome::NoTests => format!("○ {} found no tests {took}", d.step),
        Outcome::TimedOut => format!(
            "○ {} was stopped after {:.0} minutes",
            d.step,
            (d.seconds / 60.0).max(1.0)
        ),
        Outcome::Stopped => format!("○ {} was stopped", d.step),
        Outcome::NotRun(why) => format!("○ {} did not run: {}", d.step, visible(why)),
    };
    for name in d.failing.iter().take(LISTED) {
        out.push_str(&format!("\n    {}", visible(name)));
    }
    if d.failing.len() > LISTED {
        out.push_str(&format!("\n    and {} more", d.failing.len() - LISTED));
    }
    if d.outcome == Outcome::Failed
        && let Some(id) = &d.log
    {
        let file = state_dir.join("runs").join(format!("{id}.log"));
        out.push_str(&format!("\n  its whole output: {}", file.display()));
    }
    out
}

/// What there is to say besides the results.
#[derive(Default)]
struct Report {
    code: Option<String>,
    left_out: Vec<String>,
    /// The checks that are not what they were, and where that is.
    changed: Vec<String>,
    whence: String,
    /// The checks that only `--all` runs.
    later: Vec<String>,
    /// Why the result is not kept.
    unclear: Option<&'static str>,
    notes: Vec<String>,
}

impl Report {
    fn json(&self, dir: &Path, done: &[Done]) -> serde_json::Value {
        json!({
            "folder": dir.display().to_string(),
            "result": match status(done) {
                0 => "passed",
                1 => "failed",
                _ => "not-checked",
            },
            "code": self.code,
            "kept": self.code.is_some(),
            "changed_checks": self.changed,
            "not_run": self.later,
            "left_out": self.left_out,
            "steps": done,
            "notes": self.notes,
        })
    }
}

fn conclude(say: Say, report: &Report, done: &[Done]) {
    let changed = || {
        if !report.changed.is_empty() {
            say.line(&format!(
                "termos: ! what the checks run is not what it was {}: {}",
                visible(&report.whence),
                report.changed.join(", ")
            ));
        }
    };
    if done.is_empty() {
        say.line("termos: nothing was checked");
        changed();
        return;
    }
    let of = |o: fn(&Outcome) -> bool| {
        let names: Vec<&str> = done
            .iter()
            .filter(|d| o(&d.outcome))
            .map(|d| d.step.as_str())
            .collect();
        names.join(", ")
    };
    say.line("");
    say.line(&match status(done) {
        0 => format!("✓ passed: {}", of(|o| *o == Outcome::Passed)),
        1 => format!("✗ failed: {}", of(|o| *o == Outcome::Failed)),
        _ => format!(
            "○ not checked: {}",
            of(|o| !matches!(o, Outcome::Passed | Outcome::Failed))
        ),
    });
    changed();
    if !report.later.is_empty() {
        say.line(&format!(
            "termos: not run: {} (`--all` does)",
            report.later.join(", ")
        ));
    }
    if !report.left_out.is_empty() {
        say.line(&format!(
            "termos: changes in these files are not noticed: {}",
            report
                .left_out
                .iter()
                .map(|p| visible(p))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if let Some(why) = report.unclear {
        say.line(&format!("termos: the result is not kept: {why}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn done(outcome: Outcome) -> Done {
        let step = Step {
            name: "test".into(),
            command: "make test".into(),
            dir: PathBuf::new(),
            from: "Makefile".into(),
        };
        Done {
            outcome,
            ..Done::not_run(&step, "")
        }
    }

    /// Scripts go by it: only a pass of everything is one.
    #[test]
    fn the_exit_status_is_only_zero_for_a_pass() {
        let of = |all: &[Outcome]| status(&all.iter().cloned().map(done).collect::<Vec<_>>());
        use Outcome::{Failed, NoTests, NotRun, Passed, Stopped, TimedOut};
        assert_eq!(of(&[Passed, Passed]), 0);
        // Tests that are not there have not passed.
        assert_eq!(of(&[Passed, NoTests]), NOTHING);
        assert_eq!(of(&[Passed, Failed, Stopped]), 1);
        for rest in [Stopped, TimedOut, NotRun("x".into())] {
            assert_eq!(of(&[Passed, rest]), NOTHING);
        }
        assert_eq!(of(&[NoTests]), NOTHING);
        assert_eq!(of(&[]), NOTHING);
    }

    /// A pass is for the code that was checked: not for what an agent wrote
    /// meanwhile, nor for code TermOS cannot name.
    #[test]
    fn a_result_is_kept_only_for_code_that_stayed_the_same() {
        assert_eq!(same_code(Some(&"a"), Some(&"a")), None);
        assert!(same_code(Some(&"a"), Some(&"b")).is_some());
        assert!(same_code(None, Some(&"b")).is_some());
        assert!(same_code::<&str>(None, None).is_some());
    }

    #[test]
    fn a_result_names_what_failed() {
        let d = Done {
            exit: Some(101),
            failing: (0..LISTED + 2).map(|i| format!("t{i}")).collect(),
            log: Some("abc".into()),
            seconds: 1.25,
            ..done(Outcome::Failed)
        };
        let text = ended(&d, Path::new("/s"));
        assert!(text.starts_with("✗ test failed: exit status 101 (1.2 s)\n    t0\n"));
        assert!(text.contains("and 2 more"), "{text}");
        assert!(text.contains("abc.log"));
        let text = ended(&done(Outcome::NotRun("no sandbox".into())), Path::new("/s"));
        assert_eq!(text, "○ test did not run: no sandbox");
    }
}
