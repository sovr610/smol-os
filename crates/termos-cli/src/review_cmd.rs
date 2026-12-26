// SPDX-License-Identifier: GPL-3.0-or-later
//! `termos commit`: a commit in the user's own checkout (D-139), from the
//! review window or a shell.
//!
//! It shows what the commit would have and asks, each time. The commit is
//! the user's own: their hooks, editor, name and signature. What they had
//! staged is respected, and is back as it was when nothing is committed.
//!
//! An agent may be at work in the same folder. So the commit holds what the
//! user was shown: when something else is there by then, it is shown and
//! asked again.

use std::collections::BTreeSet;
use std::io::{BufRead as _, IsTerminal as _, Write as _};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};

use anyhow::{Context as _, bail};
use termos_core::paths::Paths;
use termos_core::trust::visible;
use termos_devkit::changes::{self, Cache, Change, Changes, Since};
use termos_devkit::checkout::{Checkout, Made, Own, Position, Staging};
use termos_devkit::leaks::{self, Leak};
use termos_devkit::worktrees::{self, Store, Worktree};

/// The most files listed before the question.
const LISTED: usize = 30;
/// How often `--all` starts again because something else was staged or
/// committed there meanwhile.
const TRIES: usize = 5;

#[derive(Debug, clap::Args)]
pub(crate) struct CommitArgs {
    /// The checkout, or a folder in it; default: this one.
    folder: Option<PathBuf>,
    /// The message; without it, git opens your editor.
    #[arg(long, short)]
    message: Option<String>,
    /// Commit every change, new files too, without asking.
    #[arg(long, conflicts_with = "staged")]
    all: bool,
    /// Commit only what is staged, without asking.
    #[arg(long)]
    staged: bool,
    /// Even with credentials in the changes.
    #[arg(long)]
    allow_secrets: bool,
    /// Wait for Enter when it ends (TermOS's windows).
    #[arg(long, hide = true)]
    pub(crate) wait: bool,
}

/// What goes into the commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum What {
    All,
    Staged,
}

pub(crate) fn commit_command(
    args: &CommitArgs,
    paths: &Paths,
    config_path: &std::path::Path,
) -> anyhow::Result<ExitCode> {
    let cwd = std::env::current_dir().context("cannot read this folder")?;
    let dir = args.folder.as_ref().map_or(cwd.clone(), |f| cwd.join(f));
    let config = crate::agents::load_config(config_path)?;
    let store = Store::new(&paths.data_dir, &config.worktrees);
    if let Some(wt) = store.containing(&dir).filter(Worktree::active) {
        bail!(
            "{} is in the worktree {}: `termos worktree commit {}` commits there",
            dir.display(),
            wt.name,
            wt.name
        );
    }
    let own = Own::find(&dir)?;
    // Those that changed while the user was asked, a log that a server
    // writes: they are told once, and then it does not stop the commit.
    let mut restless = BTreeSet::new();
    for _ in 0..TRIES {
        let mut held = None;
        let outcome = match once(&own, args, &mut restless, &mut held) {
            // What a Ctrl-C ended says so in its own way.
            Err(_) if STOP.load(Ordering::SeqCst) => Outcome::No,
            other => other?,
        };
        match outcome {
            Outcome::Committed => return Ok(ExitCode::SUCCESS),
            Outcome::Nothing => {
                println!("termos: nothing to commit in {}", own.label());
                return Ok(ExitCode::SUCCESS);
            }
            Outcome::No => {
                println!("termos: nothing was committed");
                return Ok(ExitCode::FAILURE);
            }
            Outcome::Unclear => return Ok(ExitCode::FAILURE),
            Outcome::Moved if args.all || args.staged => {}
            Outcome::Moved => {
                println!("\ntermos: it is not as it was shown any more; now:");
            }
        }
    }
    bail!(
        "nothing was committed: {} keeps changing (an agent at work there?)",
        own.label()
    );
}

enum Outcome {
    Committed,
    Nothing,
    /// The user or git said no.
    No,
    /// See [`Git::Unclear`]: it is said already.
    Unclear,
    /// Something else is there than what was shown.
    Moved,
}

/// Shows, asks and commits. From the moment that there is something to put
/// back, signals are `held`, until the user has been told what came of it.
fn once(
    own: &Own,
    args: &CommitArgs,
    restless: &mut BTreeSet<String>,
    held: &mut Option<Held>,
) -> anyhow::Result<Outcome> {
    let here = Position::of(own)?;
    if let Some(what) = here.during() {
        bail!(
            "git is in the middle of {what} in {}: finish it in a shell first (`git status` says how)",
            own.label()
        );
    }
    let mut cache = Cache::default();
    let mut c = changes::look(own, &Since::LastCommit, &mut cache)?;
    // Its numbers may be of before a file was written just now.
    for _ in 0..3 {
        if cache.settled() {
            break;
        }
        c = changes::look(own, &Since::LastCommit, &mut cache)?;
    }
    if let Some(f) = c.files.iter().find(|f| f.status == 'U') {
        bail!("{} has a conflict: resolve it first", visible(&f.path));
    }
    let staged = changes::staged(own)?;
    // What git was told to ignore stays out, and what has a git of its own.
    let all = c.files.iter().filter(|f| f.goes_in()).count() + c.left_out;
    if !c.uncommitted || (all == 0 && staged.is_empty()) {
        return Ok(Outcome::Nothing);
    }
    let all_staged = !staged.is_empty() && c.unstaged.is_empty();
    let what = if args.all || args.staged {
        // There is no list to see it in.
        let list = if args.all { &c.files } else { &staged };
        for f in list.iter().filter(|f| secret(f)) {
            println!("termos: {} looks like a file of secrets", visible(&f.path));
        }
        if args.all { What::All } else { What::Staged }
    } else {
        for line in listing(&own.label(), &c, &staged, restless) {
            println!("{line}");
        }
        match ask(all, staged.len(), all_staged)? {
            Some(w) => w,
            None => return Ok(Outcome::No),
        }
    };
    if what == What::Staged && staged.is_empty() {
        bail!("nothing is staged in {} (`git add` does that)", own.label());
    }
    if what == What::Staged || all_staged {
        if !args.staged && Position::of(own)? != here {
            return Ok(Outcome::Moved);
        }
        let found = leaks::staged(own)?;
        crate::worktree_cmd::no_secrets(found.clone(), args.allow_secrets, "Commit")?;
        if Position::of(own)? != here {
            return Ok(Outcome::Moved);
        }
        *held = Some(Held::new());
        return Ok(match commit(own, args, &here, (&staged, &found))? {
            Git::Committed => Outcome::Committed,
            Git::Refused => Outcome::No,
            Git::Unclear => Outcome::Unclear,
        });
    }
    // From here on a Ctrl-C ends what runs, and TermOS after it has cleaned up.
    *held = Some(Held::new());
    let Some(mut staging) = Staging::new(own, &here)? else {
        return Ok(Outcome::Moved);
    };
    let inside = worktrees::stage_known(&staging)?;
    let staged = changes::staged(&staging)?;
    // From here on it is fixed: what is written later stays out.
    if !args.all {
        let changed = changes::changed_since(own.path(), &c);
        let known = changed.is_subset(restless);
        restless.extend(changed);
        if !known || changes::beyond(&c, &staged) {
            return Ok(Outcome::Moved);
        }
    }
    if staged.is_empty() {
        return Ok(Outcome::Nothing);
    }
    let out = changes::missing(&c, &staged);
    for path in &out {
        if inside.iter().any(|i| i == path) {
            println!(
                "termos: {} stays out: it is a repository of its own",
                visible(path)
            );
        } else if !c.filters_aside {
            // (With filters set aside it only looked changed.)
            println!("termos: git leaves {} out", visible(path));
        }
    }
    let (found, allow) = (leaks::staged(&staging)?, args.allow_secrets);
    let ask = found.clone();
    let asked = unless_stopped(move || crate::worktree_cmd::no_secrets(ask, allow, "Commit"));
    match asked {
        Some(answer) => answer?,
        None => return Ok(Outcome::No),
    }
    if !staging.install()? {
        return Ok(Outcome::Moved);
    }
    let made = commit(own, args, &here, (&staged, &found));
    match made {
        Ok(Git::Committed) => return Ok(Outcome::Committed),
        Ok(Git::Unclear) => return Ok(Outcome::Unclear),
        Ok(Git::Refused) | Err(_) => {}
    }
    match staging.put_back() {
        Ok(true) => {}
        Ok(false) => println!(
            "termos: a hook or an agent staged something meanwhile, so all of it stays staged"
        ),
        Err(e) => println!("termos: all of it stays staged ({e})"),
    }
    made.map(|_| Outcome::No)
}

/// How git's commit went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Git {
    Committed,
    Refused,
    /// It did not say that it went well, but there is a new commit.
    Unclear,
}

/// Runs git's own commit of what is staged, from `here`; `agreed`: the files
/// and the credentials in them that the user was told of.
fn commit(
    own: &Own,
    args: &CommitArgs,
    here: &Position,
    agreed: (&[Change], &[Leak]),
) -> anyhow::Result<Git> {
    if STOP.load(Ordering::SeqCst) {
        return Ok(Git::Refused);
    }
    let mut c = own.user_git()?;
    c.arg("commit");
    if let Some(m) = &args.message {
        c.args(["-m", m]);
    }
    let went_well = run_to_its_end(c)?.success();
    // Not simply the last one: a hook or an agent may have made another.
    let Some(made) = here.next_commit(own) else {
        return Ok(if went_well {
            Git::Committed
        } else {
            Git::Refused
        });
    };
    let name = format!("{} {}", made.short, visible(&made.subject));
    if !went_well {
        println!("termos: git ended early, but there is a new commit, yours or an agent's: {name}");
        return Ok(Git::Unclear);
    }
    println!("termos: committed {name}");
    if let Err(e) = tell_of_more(own, here, &made, agreed) {
        println!("termos: cannot tell whether it has more than was shown ({e})");
    }
    Ok(Git::Committed)
}

/// Git reads the index again after the hooks. What they, or an agent beside
/// them, staged in that time is in the commit: said, as nobody was asked.
fn tell_of_more(
    own: &Own,
    here: &Position,
    made: &Made,
    (staged, told): (&[Change], &[Leak]),
) -> anyhow::Result<()> {
    let known: BTreeSet<&str> = staged
        .iter()
        .flat_map(|f| [Some(f.path.as_str()), f.old_path.as_deref()])
        .flatten()
        .collect();
    let mut more = changes::committed(own, here.head(), &made.id)?;
    more.retain(|p| !known.contains(p.as_str()));
    if !more.is_empty() {
        let shown: Vec<String> = more.iter().take(10).map(|p| visible(p)).collect();
        println!(
            "termos: it also has what a hook or an agent staged meanwhile: {}{}",
            shown.join(", "),
            if more.len() > 10 { ", …" } else { "" }
        );
    }
    // Also in the files that were shown: they can be others by now.
    let mut found = leaks::between(own, here.head(), &made.id)?;
    found.retain(|l| !told.iter().any(|t| t.file == l.file && t.what == l.what));
    let mut what = leaks::list(&found);
    if found.is_empty() {
        more.retain(|p| leaks::secret_name(p));
        what = more
            .iter()
            .map(|p| visible(p))
            .collect::<Vec<_>>()
            .join(", ");
    }
    if !what.is_empty() {
        println!(
            "termos: ! that looks like credentials: {what}. `git reset --soft HEAD~1` takes the commit back"
        );
    }
    Ok(())
}

/// Waits for git. Ctrl-C reaches it too; when only TermOS is told to end (its
/// window was closed), it ends git, and quickly: it has a moment itself.
fn run_to_its_end(mut c: std::process::Command) -> anyhow::Result<std::process::ExitStatus> {
    let mut git = c.spawn().context("cannot run git")?;
    #[cfg(unix)]
    loop {
        if let Some(status) = git.try_wait().context("cannot wait for git")? {
            return Ok(status);
        }
        if CLOSED.load(Ordering::SeqCst) {
            let id = rustix::process::Pid::from_child(&git);
            let _ = rustix::process::kill_process(id, rustix::process::Signal::TERM);
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    #[cfg(not(unix))]
    git.wait().context("cannot wait for git")
}

/// While this is there, Ctrl-C or a closed window ends git, but not TermOS
/// before it has put back what was staged.
struct Held;

/// The window was closed, or somebody ended TermOS.
static CLOSED: LazyLock<Arc<AtomicBool>> = LazyLock::new(|| Arc::new(AtomicBool::new(false)));

/// Whether the window is gone: then nobody presses Enter in it.
pub(crate) fn closed() -> bool {
    CLOSED.load(Ordering::SeqCst)
}

/// That, or Ctrl-C.
static STOP: LazyLock<Arc<AtomicBool>> = LazyLock::new(|| Arc::new(AtomicBool::new(false)));

/// Whether those signals do what they usually do.
static FREE: LazyLock<Arc<AtomicBool>> = LazyLock::new(|| {
    use signal_hook::consts;
    let free = Arc::new(AtomicBool::new(true));
    for signal in [
        consts::SIGINT,
        consts::SIGTERM,
        #[cfg(unix)]
        consts::SIGHUP,
    ] {
        let free = Arc::clone(&free);
        if let Err(e) = signal_hook::flag::register_conditional_default(signal, free) {
            tracing::warn!("cannot hold signal {signal}: {e}");
        }
        let mut seen = vec![&*STOP];
        if signal != consts::SIGINT {
            seen.push(&*CLOSED);
        }
        for flag in seen {
            if let Err(e) = signal_hook::flag::register(signal, Arc::clone(flag)) {
                tracing::warn!("cannot see signal {signal}: {e}");
            }
        }
    }
    free
});

impl Held {
    fn new() -> Self {
        FREE.store(false, Ordering::SeqCst);
        STOP.store(false, Ordering::SeqCst);
        Self
    }
}

/// What `work` gives, a question to the user; `None` when they pressed Ctrl-C
/// instead, which it does not see while signals are held.
fn unless_stopped<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || tx.send(work()));
    loop {
        match rx.recv_timeout(std::time::Duration::from_millis(20)) {
            Ok(done) => return Some(done),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return None,
            Err(_) if STOP.load(Ordering::SeqCst) => {
                println!();
                return None;
            }
            Err(_) => {}
        }
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        FREE.store(true, Ordering::SeqCst);
    }
}

/// Whether committing it may give a secret away, by its name.
fn secret(f: &Change) -> bool {
    f.status != 'D' && f.goes_in() && leaks::secret_name(&f.path)
}

/// What the commit could have.
fn listing(name: &str, c: &Changes, staged: &[Change], restless: &BTreeSet<String>) -> Vec<String> {
    let mut out = vec![format!(
        "{}, {}: changed since the last commit",
        visible(name),
        c.branch.as_deref().map_or_else(
            || "on no branch".to_owned(),
            |b| format!("on {}", visible(b))
        )
    )];
    let lines = |f: &Change| match (f.added, f.removed) {
        _ if f.is_repository() => "a repository of its own".to_owned(),
        (Some(a), Some(r)) => format!("+{a} -{r}"),
        _ => "binary".to_owned(),
    };
    let line = |f: &Change| {
        let name = match &f.old_path {
            Some(o) => format!("{} → {}", visible(o), visible(&f.path)),
            None => visible(&f.path),
        };
        let part = staged.iter().find(|s| s.path == f.path);
        let mark = match part {
            _ if f.hidden => "  not in the commit: git was told to ignore it".to_owned(),
            _ if f.is_repository() => "  not in the commit".to_owned(),
            Some(s) if c.unstaged.contains(&f.path) => {
                format!("  staged as {}, changed since", lines(s))
            }
            Some(_) => "  staged".to_owned(),
            None => String::new(),
        };
        let warning = if secret(f) {
            "  ! this looks like a file of secrets"
        } else if f.link && f.status == 'A' {
            "  a repository: the commit has only a link to it, not its files"
        } else {
            ""
        };
        let moving = if restless.contains(&f.path) {
            "  still changing: committed as it is when you answer"
        } else {
            ""
        };
        format!("  {} {name}  {}{mark}{moving}{warning}", f.status, lines(f))
    };
    out.extend(c.files.iter().take(LISTED).map(line));
    let rest = c.files.iter().skip(LISTED);
    let more = c.left_out + rest.len();
    if more > 0 {
        out.push(format!("  and {more} more"));
        // Not among those left out without a word.
        out.extend(rest.filter(|f| secret(f)).map(line));
    }
    // Staged, and then taken back or deleted: on the disk there is nothing
    // to see of it.
    for s in staged {
        if !c.files.iter().any(|f| f.path == s.path) && c.left_out == 0 {
            let warning = if secret(s) {
                "  ! this looks like a file of secrets"
            } else {
                ""
            };
            out.push(format!(
                "  {} {}  {}  only staged: the file is not like that now{warning}",
                s.status,
                visible(&s.path),
                lines(s)
            ));
        }
    }
    if c.filters_aside {
        out.push(
            "! This folder's own settings name programs that git runs on the files it commits (filters)."
                .into(),
        );
    }
    if c.branch.is_none() {
        out.push(
            "You are on no branch: a commit here is lost when you switch, unless you make one (`git switch -c NAME`).".into(),
        );
    }
    out
}

fn files(n: usize) -> String {
    format!("{n} file{}", if n == 1 { "" } else { "s" })
}

/// The question; `None`: no.
fn ask(all: usize, staged: usize, all_staged: bool) -> anyhow::Result<Option<What>> {
    if !std::io::stdin().is_terminal() {
        bail!("say what to commit: --all or --staged");
    }
    let both = staged > 0 && !all_staged;
    if both {
        print!(
            "Commit [s]taged ({}), [a]ll ({}) or [n]othing? ",
            files(staged),
            files(all)
        );
    } else {
        print!("Commit {}? [y/N] ", files(all));
    }
    std::io::stdout().flush().ok();
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    Ok(answer(&line, both, all_staged))
}

fn answer(line: &str, both: bool, all_staged: bool) -> Option<What> {
    match (line.trim().to_ascii_lowercase().as_str(), both) {
        ("s" | "staged", true) => Some(What::Staged),
        ("a" | "all", true) => Some(What::All),
        ("y" | "yes", false) if all_staged => Some(What::Staged),
        ("y" | "yes", false) => Some(What::All),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_says_what_each_answer_commits() {
        let change = |path: &str, status, added| Change {
            path: path.into(),
            status,
            added: Some(added),
            removed: Some(0),
            ..Change::default()
        };
        let mut files: Vec<Change> = (0..LISTED + 5)
            .map(|i| change(&format!("a{i:02}"), 'M', 1))
            .collect();
        files.push(change("tls/server.key", '?', 9));
        files.push(change("tls/z", '?', 9));
        files[2].hidden = true;
        let c = Changes {
            files,
            branch: Some("main".into()),
            unstaged: ["a01", "tls/z"].map(str::to_owned).into(),
            ..Changes::default()
        };
        let staged = [
            change("a00", 'M', 1),
            change("a01", 'M', 7),
            change("gone.txt", 'A', 2),
        ];
        let list = listing("api", &c, &staged, &BTreeSet::from(["a04".into()]));
        assert_eq!(list[0], "api, on main: changed since the last commit");
        assert_eq!(list[1], "  M a00  +1 -0  staged");
        assert_eq!(list[2], "  M a01  +1 -0  staged as +7 -0, changed since");
        assert!(list[3].contains("git was told to ignore it"), "{}", list[3]);
        assert_eq!(list[4], "  M a03  +1 -0");
        assert!(list[5].contains("still changing"), "{}", list[5]);
        // What is cut does not hide a key, nor what is only staged.
        assert_eq!(
            list[LISTED + 1..],
            [
                "  and 7 more",
                "  ? tls/server.key  +9 -0  ! this looks like a file of secrets",
                "  A gone.txt  +2 -0  only staged: the file is not like that now",
            ]
        );
    }

    #[test]
    fn only_a_clear_answer_commits() {
        assert_eq!(answer("y\n", false, false), Some(What::All));
        assert_eq!(answer("Yes\n", false, true), Some(What::Staged));
        assert_eq!(answer("s\n", true, false), Some(What::Staged));
        assert_eq!(answer("a\n", true, false), Some(What::All));
        // `y` does not say which.
        assert_eq!(answer("y\n", true, false), None);
        for no in ["", "\n", "n\n", "x", "s\n"] {
            assert_eq!(answer(no, false, false), None, "{no:?}");
        }
    }
}
