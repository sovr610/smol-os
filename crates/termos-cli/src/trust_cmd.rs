// SPDX-License-Identifier: GPL-3.0-or-later
//! `termos trust`: which repositories may run their own hooks, MCP
//! servers, setup commands and tasks (D-131), and the question before
//! `termos worktree new` and `termos harness` let one. And whether agents
//! are told a project's rules (D-154).

use std::io::{BufRead as _, IsTerminal as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::Context as _;
use termos_core::paths::Paths;
use termos_core::rules::ForAgents;
use termos_core::trust::{Opens, TrustStore, visible};
use termos_devkit::trust::{self, Check};
use termos_devkit::worktrees::Worktree;

#[derive(Debug, clap::Args)]
pub(crate) struct TrustArgs {
    /// The project (default: the current folder).
    #[arg(value_name = "DIR")]
    dir: Option<PathBuf>,
    /// Trust it, and use its rules for agents, without asking.
    #[arg(long, short, conflicts_with_all = ["no", "forget", "list"])]
    yes: bool,
    /// Do not trust it: agents work there without its own commands and rules.
    #[arg(long, conflicts_with_all = ["forget", "list"])]
    no: bool,
    /// Forget the answer; TermOS asks again.
    #[arg(long, conflicts_with = "list")]
    forget: bool,
    /// Every repository with an answer.
    #[arg(long)]
    list: bool,
    /// Show everything it brings, however much.
    #[arg(long)]
    all: bool,
    /// Ask only about this layout or saved command of its `termos.toml`
    /// (`layout:NAME`, `snippet:NAME`): the desktop does when you open one.
    #[arg(long, value_name = "WHAT", conflicts_with_all = ["forget", "list"])]
    open: Option<Opens>,
}

pub(crate) fn trust_command(a: &TrustArgs, paths: &Paths) -> anyhow::Result<ExitCode> {
    let store = TrustStore::new(&paths.data_dir);
    if a.list {
        let all = store.list();
        if all.is_empty() {
            println!("No repository has been asked about yet.");
        }
        for e in all {
            let t = trust::tally(&e);
            let now = trust::check(Some(&paths.data_dir), &e.repo);
            let what = if now.items.is_empty() || now.repo != e.repo {
                // Nothing there to run now: what was answered before.
                match (t.yes, t.no) {
                    (0, 0) => "not asked",
                    (0, _) => "not trusted",
                    (_, 0) => "trusted",
                    _ => "in part",
                }
            } else if now.allowed() {
                "trusted"
            } else if now.unanswered() {
                "changed"
            } else {
                "not trusted"
            };
            let more: String = [
                ("language servers", t.servers),
                ("checks without a sandbox", t.checks),
                ("rules for agents", t.agents),
            ]
            .iter()
            .filter_map(|(name, a)| Some((name, if (*a)? { "yes" } else { "no" })))
            .map(|(name, a)| format!("  ({name}: {a})"))
            .collect();
            println!("{what:<12} {}{more}", e.repo.display());
        }
        return Ok(ExitCode::SUCCESS);
    }
    let dir = match &a.dir {
        Some(d) => d.clone(),
        None => std::env::current_dir()?,
    };
    let dir = dir
        .canonicalize()
        .with_context(|| format!("cannot open {}", dir.display()))?;
    if let Some(what) = &a.open {
        // The nearest one, as the desktop finds it.
        let files = termos_core::project::files(&dir);
        let mut found = files
            .iter()
            .filter_map(|f| trust::opening(Some(&paths.data_dir), f.parent()?, what));
        let Some(check) = found.next() else {
            anyhow::bail!(
                "no termos.toml in {} or above has a {}",
                dir.display(),
                named(what)
            );
        };
        if check.items.is_empty() {
            println!("The {} runs no commands.", named(what));
        } else if a.yes || a.no {
            save_opening(&check, paths, what, a.yes)?;
        } else if check.allowed() {
            println!(
                "You let the {} run already (`--no` changes that).",
                named(what)
            );
        } else {
            ask_opening(&check, paths, what)?;
        }
        return Ok(ExitCode::SUCCESS);
    }
    let check = trust::everything(Some(&paths.data_dir), &dir);
    if a.forget {
        if store.forget(&check.repo)? {
            println!("termos: forgot the answer for {}", check.repo.display());
        } else {
            println!("termos: there was no answer for {}", check.repo.display());
        }
        return Ok(ExitCode::SUCCESS);
    }
    // Once answered, it goes with the rest.
    let servers = trust::language_servers(Some(&paths.data_dir), &dir);
    if !servers.unanswered() {
        let may = if a.yes || a.no {
            servers
                .save(&paths.data_dir, a.yes)
                .context("cannot keep the answer")?;
            a.yes
        } else {
            servers.allowed()
        };
        println!(
            "Language servers for Claude Code (when `[agents] claude-lsp` is on): {} here, which {} its build scripts{}.",
            if may {
                "they may start"
            } else {
                "they do not start"
            },
            if may { "runs" } else { "would run" },
            if a.yes || a.no {
                ""
            } else if may {
                " (`--no` or `--forget` changes that)"
            } else {
                " (`--yes` or `--forget` changes that)"
            }
        );
    }
    let checks = trust::unsandboxed_checks(Some(&paths.data_dir), &dir);
    if !checks.unanswered() {
        if a.no {
            checks
                .save(&paths.data_dir, false)
                .context("cannot keep the answer")?;
        }
        // `--yes` is about its commands, and no yes to this.
        println!(
            "Its checks where there is no sandbox (`termos check`, the harness): {}.",
            if checks.allowed() && !a.no {
                "they run as you, also on code an agent wrote (`--no` or `--forget` changes that)"
            } else {
                "they do not run (after `--forget`, `termos check` asks again)"
            }
        );
    }
    if check.items.is_empty() {
        println!(
            "{} brings no commands of its own{}.",
            check.repo.display(),
            if ForAgents::find(&dir).is_empty() {
                ": nothing to ask about"
            } else {
                ""
            }
        );
        rules(a, paths, &dir)?;
        return Ok(ExitCode::SUCCESS);
    }
    let answer = if a.yes {
        true
    } else if a.no {
        false
    } else {
        print!("{}", trust::describe(&check, a.all));
        if check.allowed() {
            println!("You trust it (`--no` or `--forget` changes that).");
        } else if !check.unanswered() {
            println!("You do not trust it (`--yes` or `--forget` changes that).");
        } else if std::io::stdin().is_terminal() {
            let yes = ask("Trust it?")?;
            save(&check, paths, yes)?;
        } else {
            println!("Not answered yet (`--yes` or `--no` answers).");
        }
        rules(a, paths, &dir)?;
        return Ok(ExitCode::SUCCESS);
    };
    save(&check, paths, answer)?;
    rules(a, paths, &dir)?;
    Ok(ExitCode::SUCCESS)
}

/// What the project tells TermOS's own agent (D-154): the answer about it, or
/// the question. `--yes` and `--no` are about it, too.
fn rules(a: &TrustArgs, paths: &Paths, dir: &Path) -> anyhow::Result<()> {
    let found = ForAgents::find(dir);
    if found.is_empty() {
        return Ok(());
    }
    let check = trust::for_agents(Some(&paths.data_dir), dir, &found.what());
    if a.yes || a.no {
        return save_rules(&check, paths, a.yes);
    }
    if check.unanswered() {
        return settle_rules(paths, dir, &found, false);
    }
    println!(
        "Its {}: TermOS's agent {} (`--forget` makes TermOS ask again).",
        found.what(),
        if check.allowed() {
            "works by them"
        } else {
            "works without them"
        }
    );
    Ok(())
}

fn save_rules(check: &Check, paths: &Paths, yes: bool) -> anyhow::Result<()> {
    check
        .save(&paths.data_dir, yes)
        .context("cannot keep the answer")?;
    println!(
        "termos: agents work {} the project's {}",
        if yes { "by" } else { "without" },
        check.items[0].what
    );
    Ok(())
}

/// Asks whether agents may be told what the project around `dir` has for them,
/// when that is open. `trust` (`--trust`) says yes then; without a terminal they
/// are not told, and TermOS says so.
pub(crate) fn settle_rules(
    paths: &Paths,
    dir: &Path,
    found: &ForAgents,
    trust: bool,
) -> anyhow::Result<()> {
    let what = found.what();
    let check = trust::for_agents(Some(&paths.data_dir), dir, &what);
    if !check.unanswered() {
        return Ok(());
    }
    if trust {
        return save_rules(&check, paths, true);
    }
    eprintln!(
        "This project has {what}.\n\
         They tell agents how to work here. What an agent may do stays the same. TermOS does not ask again when they change."
    );
    if std::io::stdin().is_terminal() {
        let yes = ask("Use them?")?;
        return save_rules(&check, paths, yes);
    }
    eprintln!("termos: not answered yet (`termos trust` asks)");
    Ok(())
}

fn save(check: &Check, paths: &Paths, trusted: bool) -> anyhow::Result<()> {
    check
        .save(&paths.data_dir, trusted)
        .context("cannot keep the answer")?;
    println!(
        "termos: {} {}",
        check.repo.display(),
        if trusted {
            "is trusted"
        } else {
            "is not trusted: agents work there without its own commands"
        }
    );
    Ok(())
}

pub(crate) fn ask(question: &str) -> anyhow::Result<bool> {
    print!("{question} [y/N] ");
    std::io::stdout().flush().ok();
    let mut line = String::new();
    if std::io::stdin().lock().read_line(&mut line)? == 0 {
        // The end of the input is no answer: nothing is kept.
        println!();
        anyhow::bail!("not answered");
    }
    Ok(matches!(line.trim(), "y" | "Y" | "yes"))
}

/// Whether the project at `dir` may run its own commands, asking when that
/// is open: `trust` (`--trust`) says yes; in a terminal the user does;
/// elsewhere it may not, and TermOS says so.
pub(crate) fn settle(paths: &Paths, dir: &Path, trust: bool) -> anyhow::Result<bool> {
    let check = trust::check(Some(&paths.data_dir), dir);
    if check.allowed() {
        return Ok(true);
    }
    if trust {
        save(&check, paths, true)?;
        return Ok(true);
    }
    if check.unanswered() {
        eprint!("{}", trust::describe(&check, false));
        if std::io::stdin().is_terminal() {
            let yes = ask("Trust it?")?;
            save(&check, paths, yes)?;
            return Ok(yes);
        }
        eprintln!("termos: going on without them (`--trust`, or `termos trust` first)");
    }
    Ok(false)
}

/// `layout dev`, `saved command deploy`.
fn named(what: &Opens) -> String {
    match what {
        Opens::Layout(n) => format!("layout {}", visible(n)),
        Opens::Snippet(n) => format!("saved command {}", visible(n)),
    }
}

fn save_opening(check: &Check, paths: &Paths, what: &Opens, may: bool) -> anyhow::Result<()> {
    check
        .save(&paths.data_dir, may)
        .context("cannot keep the answer")?;
    println!(
        "termos: the {} of {} {}",
        named(what),
        check.repo.display(),
        if may { "may run" } else { "will not run" }
    );
    Ok(())
}

fn ask_opening(check: &Check, paths: &Paths, what: &Opens) -> anyhow::Result<bool> {
    print!("{}", trust::describe(check, true));
    let yes = ask("Let it run here, now and later?")?;
    save_opening(check, paths, what, yes)?;
    Ok(yes)
}

/// Whether the user lets `what`, which the `termos.toml` in `root` names,
/// run (D-135); asks when that is open and there is a terminal.
pub(crate) fn settle_opening(paths: &Paths, root: &Path, what: &Opens) -> anyhow::Result<bool> {
    let Some(check) = trust::opening(Some(&paths.data_dir), root, what) else {
        return Ok(false);
    };
    if check.unanswered() && std::io::stdin().is_terminal() {
        return ask_opening(&check, paths, what);
    }
    Ok(check.allowed())
}

/// Whether the language servers `names` may run for an agent, asking once
/// for each project; without a terminal they do not.
pub(crate) fn settle_servers(paths: &Paths, check: &Check, names: &[&str]) -> anyhow::Result<bool> {
    if !check.unanswered() || !std::io::stdin().is_terminal() {
        return Ok(check.allowed());
    }
    println!(
        "Language servers for Claude Code in {}: {}.",
        check.repo.display(),
        names.join(", ")
    );
    println!(
        "It then sees type errors after each edit. They run this project's build scripts as you, and can need much memory."
    );
    let yes = ask("Start them here?")?;
    check
        .save(&paths.data_dir, yes)
        .context("cannot keep the answer")?;
    Ok(yes)
}

/// The folders a worktree's own commands come from: its own, and the main
/// checkout when only that one has a `termos.toml`.
fn sources(wt: &Worktree) -> Vec<&Path> {
    let mut v = vec![wt.path.as_path()];
    if !wt.path.join("termos.toml").exists() && wt.repo.join("termos.toml").exists() {
        v.push(&wt.repo);
    }
    v
}

/// [`settle`] for a worktree's setup and servers.
pub(crate) fn settle_worktree(paths: &Paths, wt: &Worktree, trust: bool) -> anyhow::Result<bool> {
    for dir in sources(wt) {
        if !settle(paths, dir, trust)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Whether a worktree's setup and servers may run, as answered.
pub(crate) fn worktree_trusted(paths: &Paths, wt: &Worktree) -> bool {
    sources(wt)
        .into_iter()
        .all(|d| trust::check(Some(&paths.data_dir), d).allowed())
}
