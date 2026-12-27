// SPDX-License-Identifier: GPL-3.0-or-later
//! `termos worktree`: a git worktree per task (M12a, D-113, D-114).
//!
//! Each command takes the worktree's name, or works on the worktree it is
//! run in. What goes to git runs through the user's own `git` (hooks,
//! editor, credentials); pull requests through `gh` or `glab` when they
//! are installed, else the forge's page for one.

use std::io::IsTerminal as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use anyhow::{Context as _, bail};
use clap::Subcommand;
use termos_core::config::Config;
use termos_core::paths::Paths;
use termos_core::trust::visible;
use termos_devkit::changes;
use termos_devkit::check_words::{self, Known, Standing};
use termos_devkit::checkout::Checkout as _;
use termos_devkit::follow::Follows;
use termos_devkit::forge::tool::Tool;
use termos_devkit::forge::{self, Place, Pull};
use termos_devkit::leaks;
use termos_devkit::worktrees::{
    self, Hooks, Merged, NewWorktree, ProjectSettings, Repo, State, Store, Worktree, WorktreeError,
};

#[derive(Debug, Subcommand)]
pub(crate) enum WorktreeCmd {
    /// Make a worktree: a branch from the one you are on, its own folder
    /// and ports, ignored files such as `.env` copied in, then the
    /// project's setup (`[worktree]` in termos.toml).
    New {
        /// Its name (and its branch's, after `[worktrees] branch-prefix`);
        /// default: from the title, else task-<n>.
        name: Option<String>,
        /// What it is for.
        #[arg(long, short)]
        title: Option<String>,
        /// Start from this branch or commit instead of the current one.
        #[arg(long)]
        from: Option<String>,
        /// Check out this existing branch instead of making one.
        #[arg(long)]
        branch: Option<String>,
        /// No ports for it.
        #[arg(long)]
        no_ports: bool,
        /// Skip the setup commands.
        #[arg(long)]
        no_setup: bool,
        /// Trust the repository's own commands without asking.
        #[arg(long)]
        trust: bool,
        /// Copy the changes not committed here into it; they stay here too.
        #[arg(long, conflicts_with = "no_changes")]
        with_changes: bool,
        /// Leave them, without asking.
        #[arg(long)]
        no_changes: bool,
        /// Then open it as a workspace in this TermOS session, its agent
        /// starting with the title as its first message.
        #[arg(long)]
        open: bool,
    },
    /// The worktrees TermOS made: name, branch, ports, changes.
    List {
        /// Archived and discarded ones too.
        #[arg(long)]
        all: bool,
        /// Every repository's, not only this one's.
        #[arg(long)]
        everywhere: bool,
    },
    /// What a worktree changed against the branch it started from.
    Status { name: Option<String> },
    /// The whole diff against the base, new files included.
    Diff { name: Option<String> },
    /// Its environment (`PORT`, `TERMOS_PORT_0` …), as NAME=value lines.
    Env { name: Option<String> },
    /// Copies the ignored files again and runs the setup commands.
    Setup {
        name: Option<String>,
        /// Trust the repository's own commands without asking.
        #[arg(long)]
        trust: bool,
    },
    /// Commits every change (`git add -A`, then git's own commit, with its
    /// hooks and editor).
    Commit {
        name: Option<String>,
        /// The message; without it, git opens your editor.
        #[arg(long, short)]
        message: Option<String>,
        /// Even with credentials in the changes.
        #[arg(long)]
        allow_secrets: bool,
    },
    /// Merges its branch into the one it started from, then archives it
    /// (`[worktrees] archive-merged`).
    Merge {
        name: Option<String>,
        /// Keep the worktree after merging.
        #[arg(long)]
        keep: bool,
        /// Even with credentials in the changes.
        #[arg(long)]
        allow_secrets: bool,
    },
    /// Pushes its branch and opens a pull request (`gh`, `glab`), or shows
    /// the page to open one.
    Pr {
        name: Option<String>,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        draft: bool,
        /// Open it in another repository than the one with the branch (the
        /// one that was forked) without asking.
        #[arg(long)]
        yes: bool,
        /// Even with credentials in the changes.
        #[arg(long)]
        allow_secrets: bool,
    },
    /// Removes its folder and keeps its branch.
    Archive {
        name: Option<String>,
        /// Even with changes not committed.
        #[arg(long)]
        force: bool,
    },
    /// Removes its folder and its branch, changes included.
    Discard {
        name: Option<String>,
        #[arg(long)]
        yes: bool,
    },
    /// Checks an archived or discarded worktree out again.
    Restore { name: String },
    /// Forgets an archived or discarded worktree for good.
    Forget { name: String },
    /// Opens it as a workspace in this TermOS session (agent, shell,
    /// servers).
    Open { name: Option<String> },
}

pub(crate) fn worktree_command(
    action: &WorktreeCmd,
    paths: &Paths,
    config_path: &Path,
) -> anyhow::Result<ExitCode> {
    let config = crate::agents::load_config(config_path)?;
    let store = Store::new(&paths.data_dir, &config.worktrees);
    let cwd = std::env::current_dir().context("cannot read this folder")?;
    match action {
        WorktreeCmd::New {
            name,
            title,
            from,
            branch,
            no_ports,
            no_setup,
            trust,
            with_changes,
            no_changes,
            open,
        } => {
            let made = (|| -> anyhow::Result<()> {
                // In a worktree TermOS made, the repository is the one on
                // record: an agent can write the `.git` file there (D-131).
                let (repo, here) = match store.containing(&cwd).filter(Worktree::active) {
                    Some(w) => (Repo { root: w.repo }, Some(w.branch)),
                    None => (Repo::find(&cwd)?, None),
                };
                // From the branch the user is on, which there is its own.
                let from = from.clone().or(here.filter(|_| branch.is_none()));
                // From the menu nothing has said what it is for yet.
                let title = match title {
                    None if *open && name.is_none() && branch.is_none() => ask_task()?,
                    t => t.clone(),
                };
                let wt = store.create(
                    &repo,
                    &NewWorktree {
                        name: name.clone(),
                        from,
                        branch: branch.clone(),
                        title: title.clone().unwrap_or_default(),
                        origin: String::new(),
                        ports: !no_ports,
                        hooks: Hooks::On,
                    },
                )?;
                println!(
                    "termos: worktree {} on {} (from {}) in {}",
                    wt.name,
                    wt.branch,
                    short(&wt.base),
                    wt.path.display()
                );
                if let Some((first, count)) = wt.ports {
                    println!(
                        "termos: ports {first}-{} (PORT={first})",
                        first + count.saturating_sub(1)
                    );
                }
                if !no_changes {
                    offer_changes(&store, &cwd, &wt, *with_changes)?;
                }
                if !no_setup {
                    set_up(&store, paths, &wt, *trust)?;
                }
                if *open {
                    open_in_termos(&wt, "worktree.start")?;
                }
                Ok(())
            })();
            // Made for a TermOS window: keep it open on a problem.
            crate::agents::pause(*open && made.is_err(), made.map(|()| ExitCode::SUCCESS))
        }
        WorktreeCmd::List { all, everywhere } => {
            list(&store, &cwd, *all, *everywhere)?;
            Ok(ExitCode::SUCCESS)
        }
        WorktreeCmd::Status { name } => {
            let wt = resolve(&store, &cwd, name.as_deref())?;
            status(&wt)?;
            if let Some(k) = known_checks(paths, &wt) {
                let when = if k.current {
                    ""
                } else {
                    " (before the last changes)"
                };
                let says: Vec<String> = std::iter::once(&k.text)
                    .chain(&k.remarks)
                    .map(|t| visible(t))
                    .collect();
                println!("  checks: {}{when}", says.join(" · "));
            }
            Ok(ExitCode::SUCCESS)
        }
        WorktreeCmd::Diff { name } => {
            let wt = active(&store, &cwd, name.as_deref())?;
            print!("{}", changes::diff_text(&wt)?);
            Ok(ExitCode::SUCCESS)
        }
        WorktreeCmd::Env { name } => {
            let wt = active(&store, &cwd, name.as_deref())?;
            for (k, v) in wt.env() {
                println!("{k}={v}");
            }
            Ok(ExitCode::SUCCESS)
        }
        WorktreeCmd::Setup { name, trust } => {
            let wt = active(&store, &cwd, name.as_deref())?;
            set_up(&store, paths, &wt, *trust)?;
            Ok(ExitCode::SUCCESS)
        }
        WorktreeCmd::Commit {
            name,
            message,
            allow_secrets,
        } => {
            let wt = active(&store, &cwd, name.as_deref())?;
            commit(&wt, message.as_deref(), *allow_secrets)
        }
        WorktreeCmd::Merge {
            name,
            keep,
            allow_secrets,
        } => {
            let wt = active(&store, &cwd, name.as_deref())?;
            no_secrets(leaks::in_branch(&wt)?, *allow_secrets, "Merge")?;
            // Merging archives the worktree.
            let failed = failed_checks(paths, &wt);
            merge(&store, &config, &wt, *keep)?;
            if let Some(how) = failed {
                println!("termos: ! its checks fail: {how}");
            }
            Ok(ExitCode::SUCCESS)
        }
        WorktreeCmd::Pr {
            name,
            title,
            draft,
            yes,
            allow_secrets,
        } => {
            let wt = active(&store, &cwd, name.as_deref())?;
            no_secrets(leaks::in_branch(&wt)?, *allow_secrets, "Push")?;
            let failed = failed_checks(paths, &wt);
            let ask = NewPull {
                title: title.as_deref(),
                draft: *draft,
                yes: *yes,
                failed: failed.as_deref(),
            };
            pull_request(&store, paths, &wt, &ask)?;
            Ok(ExitCode::SUCCESS)
        }
        WorktreeCmd::Archive { name, force } => {
            let wt = active(&store, &cwd, name.as_deref())?;
            let w = store.archive(&wt, *force)?;
            println!(
                "termos: archived {} (its branch {} stays; `termos worktree restore {}`)",
                w.name, w.branch, w.name
            );
            Ok(ExitCode::SUCCESS)
        }
        WorktreeCmd::Discard { name, yes } => {
            let wt = active(&store, &cwd, name.as_deref())?;
            if !yes
                && !confirm(&format!(
                    "Discard {} ({}): its folder and branch {}, changes included?",
                    wt.name,
                    wt.path.display(),
                    wt.branch
                ))?
            {
                println!("termos: kept");
                return Ok(ExitCode::FAILURE);
            }
            let w = store.discard(&wt)?;
            println!(
                "termos: discarded {} (`termos worktree restore {}` brings it back)",
                w.name, w.name
            );
            Ok(ExitCode::SUCCESS)
        }
        WorktreeCmd::Restore { name } => {
            let wt = resolve(&store, &cwd, Some(name))?;
            let w = store.restore(&wt)?;
            println!(
                "termos: restored {} in {}{}",
                w.name,
                w.path.display(),
                if w.ports.is_some() {
                    format!(", ports {}", w.ports_text())
                } else {
                    String::new()
                }
            );
            set_up(&store, paths, &w, false)?;
            Ok(ExitCode::SUCCESS)
        }
        WorktreeCmd::Forget { name } => {
            let wt = resolve(&store, &cwd, Some(name))?;
            store.forget(&wt)?;
            println!("termos: forgot {}", wt.name);
            Ok(ExitCode::SUCCESS)
        }
        WorktreeCmd::Open { name } => {
            let wt = active(&store, &cwd, name.as_deref())?;
            open_in_termos(&wt, "worktree.open")?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

/// A commit or branch for a line: commits shortened.
fn short(base: &str) -> &str {
    if base.len() == 40 && base.chars().all(|c| c.is_ascii_hexdigit()) {
        &base[..10]
    } else {
        base
    }
}

/// `name` (or a folder in it, which no two worktrees share), else the
/// worktree `cwd` is in.
fn resolve(store: &Store, cwd: &Path, name: Option<&str>) -> anyhow::Result<Worktree> {
    match name {
        Some(n) if Path::new(n).is_absolute() => store
            .containing(Path::new(n))
            .ok_or_else(|| anyhow::anyhow!("{n} is not in a worktree TermOS made")),
        Some(n) => Ok(store.get(Repo::find(cwd).ok().as_ref(), n)?),
        None => store.containing(cwd).ok_or_else(|| {
            anyhow::anyhow!(
                "this folder is not in a worktree TermOS made; name one (`termos worktree list`)"
            )
        }),
    }
}

fn active(store: &Store, cwd: &Path, name: Option<&str>) -> anyhow::Result<Worktree> {
    let wt = resolve(store, cwd, name)?;
    if !wt.active() {
        bail!(
            "{} is {}; `termos worktree restore {}` first",
            wt.name,
            wt.state.name(),
            wt.name
        );
    }
    Ok(wt)
}

/// Stops before credentials reach a commit, a branch or a remote (D-131):
/// asked in a terminal, refused elsewhere, let through with
/// `--allow-secrets`.
pub(crate) fn no_secrets(found: Vec<leaks::Leak>, allow: bool, doing: &str) -> anyhow::Result<()> {
    if found.is_empty() || allow {
        return Ok(());
    }
    eprintln!("termos: there are credentials in the changes:");
    for l in found.iter().take(20) {
        eprintln!("  {}:{}  {}", l.file, l.line, l.describe());
    }
    if found.len() > 20 {
        eprintln!("  and {} more", found.len() - 20);
    }
    if std::io::stdin().is_terminal() && confirm(&format!("{doing} them anyway?"))? {
        return Ok(());
    }
    bail!(
        "stopped; {}, or pass --allow-secrets if they are meant to be there",
        leaks::advice(&found)
    );
}

/// Copies the ignored files and runs the setup, as the project says; the
/// setup only when its commands are trusted (D-131).
fn set_up(store: &Store, paths: &Paths, wt: &Worktree, trust: bool) -> anyhow::Result<()> {
    let settings = ProjectSettings::load(wt)?;
    let copied = worktrees::copy_ignored(wt, &settings.copy)?;
    if !copied.is_empty() {
        println!("termos: copied {}", copied.join(", "));
    }
    let runs = !settings.setup.is_empty() || !settings.servers.is_empty();
    let trusted = !runs || crate::trust_cmd::settle_worktree(paths, wt, trust)?;
    if !settings.setup.is_empty() && !trusted {
        println!(
            "termos: the setup was not run: this repository's commands are not trusted (`termos trust`, then `termos worktree setup {}`)",
            wt.name
        );
        return Ok(());
    }
    if !settings.setup.is_empty() {
        println!("termos: setting up (`[worktree] setup` in termos.toml)");
        worktrees::run_setup(wt, &settings.setup, &mut std::io::stdout())?;
    }
    store.mark_set_up(wt)?;
    Ok(())
}

fn list(store: &Store, cwd: &Path, all: bool, everywhere: bool) -> anyhow::Result<()> {
    let repo = Repo::find(cwd).ok();
    let mut shown: Vec<Worktree> = store
        .list()?
        .into_iter()
        .filter(|w| all || w.active())
        .filter(|w| {
            everywhere
                || repo
                    .as_ref()
                    .is_none_or(|r| worktrees::same_path(&w.repo, &r.root))
        })
        .collect();
    shown.sort_by(|a, b| (&a.repo, a.created).cmp(&(&b.repo, b.created)));
    if shown.is_empty() {
        println!(
            "No worktrees{}. Make one with `termos worktree new`.",
            if repo.is_some() && !everywhere {
                " in this repository"
            } else {
                ""
            }
        );
        return Ok(());
    }
    let here = store.containing(cwd).map(|w| w.name);
    let name_w = shown
        .iter()
        .map(|w| w.name.len())
        .max()
        .unwrap_or(0)
        .max(12);
    let branch_w = shown
        .iter()
        .map(|w| w.branch.len())
        .max()
        .unwrap_or(0)
        .max(12);
    let mut last_repo: Option<PathBuf> = None;
    for w in shown {
        if (repo.is_none() || everywhere) && last_repo.as_ref() != Some(&w.repo) {
            println!("{}", w.repo.display());
            last_repo = Some(w.repo.clone());
        }
        let mark = if here.as_deref() == Some(w.name.as_str()) {
            '●'
        } else {
            ' '
        };
        let what = if w.active() {
            match changes::of(&w) {
                Ok(c) => {
                    let mut parts = Vec::new();
                    if c.ahead > 0 {
                        parts.push(format!(
                            "{} commit{}",
                            c.ahead,
                            if c.ahead == 1 { "" } else { "s" }
                        ));
                    }
                    if c.uncommitted {
                        parts.push("changes".to_owned());
                    }
                    if c.behind > 0 {
                        parts.push(format!("{} behind", c.behind));
                    }
                    if parts.is_empty() {
                        "no changes".to_owned()
                    } else {
                        parts.join(", ")
                    }
                }
                Err(e) => format!("({e})"),
            }
        } else {
            w.state.name().to_owned()
        };
        println!(
            "{mark} {:<name_w$} {:<branch_w$} {:<11} {}{}",
            w.name,
            w.branch,
            w.ports_text(),
            what,
            w.pr.as_deref()
                .map(|p| format!("  {p}"))
                .unwrap_or_default()
        );
    }
    Ok(())
}

/// What TermOS knows of the project's checks on the worktree's work.
fn known_checks(paths: &Paths, wt: &Worktree) -> Option<Known> {
    wt.active()
        .then(|| check_words::known(&paths.state_dir, &wt.path))
        .flatten()
}

/// How they failed, on exactly the code that is there.
fn failed_checks(paths: &Paths, wt: &Worktree) -> Option<String> {
    known_checks(paths, wt)
        .filter(|k| k.current && k.standing == Standing::Failed)
        .map(|k| visible(&k.text))
}

fn status(wt: &Worktree) -> anyhow::Result<()> {
    println!("{}  {} → {}", wt.name, wt.branch, short(&wt.base));
    if !wt.title.is_empty() {
        println!("  {}", wt.title);
    }
    println!("  {}", wt.path.display());
    if wt.ports.is_some() {
        println!("  ports {}", wt.ports_text());
    }
    if let Some(pr) = &wt.pr {
        println!("  pull request {pr}");
    }
    if !wt.active() {
        println!("  {}", wt.state.name());
        return Ok(());
    }
    let c = changes::of(wt)?;
    println!(
        "  {} commit{} ahead, {} behind{}; +{} -{}",
        c.ahead,
        if c.ahead == 1 { "" } else { "s" },
        c.behind,
        if c.uncommitted {
            ", changes not committed"
        } else {
            ""
        },
        c.added(),
        c.removed()
    );
    for f in &c.files {
        let n = match (f.added, f.removed) {
            (Some(a), Some(r)) => format!("+{a} -{r}"),
            _ => "binary".to_owned(),
        };
        let name = match &f.old_path {
            Some(o) => format!("{o} → {}", f.path),
            None => f.path.clone(),
        };
        println!("  {} {name}  {n}", f.status);
    }
    Ok(())
}

fn commit(wt: &Worktree, message: Option<&str>, allow_secrets: bool) -> anyhow::Result<ExitCode> {
    worktrees::stage_all(wt)?;
    if !worktrees::has_staged(wt) {
        println!("termos: nothing to commit in {}", wt.name);
        return Ok(ExitCode::SUCCESS);
    }
    no_secrets(leaks::staged(wt)?, allow_secrets, "Commit")?;
    let mut c = wt.user_git()?;
    c.arg("commit");
    match message {
        Some(m) => {
            c.args(["-m", m]);
        }
        None if !wt.title.is_empty() => {
            // The title to start from, in git's editor.
            c.args(["-e", "-m", &wt.title]);
        }
        None => {}
    }
    let s = c.status().context("cannot run git")?;
    Ok(if s.success() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn merge(store: &Store, config: &Config, wt: &Worktree, keep: bool) -> anyhow::Result<()> {
    match worktrees::merge(wt)? {
        Merged::UpToDate => println!(
            "termos: {} already has everything in {}",
            wt.base, wt.branch
        ),
        Merged::FastForward(c) => {
            println!(
                "termos: {} moved forward to {} ({})",
                wt.base,
                wt.branch,
                &c[..10.min(c.len())]
            );
        }
        Merged::Commit(c) => {
            println!(
                "termos: merged {} into {} ({})",
                wt.branch,
                wt.base,
                &c[..10.min(c.len())]
            );
        }
    }
    if config.worktrees.archive_merged && !keep {
        let w = match store.archive(wt, false) {
            Ok(w) => w,
            Err(e @ WorktreeError::Inside(_)) => {
                println!("termos: the worktree stays: {e}");
                return Ok(());
            }
            Err(e) => return Err(e.into()),
        };
        let deleted = store.delete_merged_branch(&w).is_ok();
        println!(
            "termos: archived {}{}",
            w.name,
            if deleted { ", its branch deleted" } else { "" }
        );
    }
    Ok(())
}

/// What is asked of a new pull request.
struct NewPull<'a> {
    title: Option<&'a str>,
    draft: bool,
    /// Also in another repository.
    yes: bool,
    /// How the checks failed here.
    failed: Option<&'a str>,
}

/// Where the pull request of a branch goes, and from where.
struct Route {
    from: Place,
    to: Place,
}

impl Route {
    fn is_fork(&self) -> bool {
        !self.from.is(&self.to)
    }
}

fn pull_request(
    store: &Store,
    paths: &Paths,
    wt: &Worktree,
    new: &NewPull<'_>,
) -> anyhow::Result<()> {
    let c = changes::of(wt)?;
    if c.uncommitted {
        bail!(
            "{} has changes not committed; `termos worktree commit {}` first",
            wt.name,
            wt.name
        );
    }
    if c.ahead == 0 {
        bail!(
            "{} has no commits that {} lacks",
            wt.branch,
            short(&wt.base)
        );
    }
    let repo = Repo {
        root: wt.repo.clone(),
    };
    if !repo.branch_exists(&wt.base) {
        bail!(
            "{} started from a commit, not a branch; push it and choose a base on the forge",
            wt.name
        );
    }
    let place = |url: &str| forge::place_here(url, &paths.state_dir);
    let pushed = forge::pushed(wt, &wt.branch, &place)?;
    let route = pushed.place.map(|from| Route {
        to: forge::base_of(&forge::remotes_of(wt, &place), &from),
        from,
    });
    // Before anything leaves this computer. One that is there already only
    // gets the new commits.
    let fork = route.as_ref().filter(|r| r.is_fork() && !new.yes);
    let known = |r: &Route| {
        let pull = wt.pr.as_deref().and_then(|u| Pull::parse(u, r.to.kind));
        pull.is_some_and(|p| p.place.is(&r.to))
    };
    if let Some(r) = fork.filter(|r| !known(r))
        && !sure_of(r, &pushed.remote)?
    {
        println!("termos: nothing was pushed");
        return Ok(());
    }
    let remote = &pushed.remote;
    println!("termos: pushing {} to {remote}", wt.branch);
    let s = wt
        .user_git()?
        .args(["push", "-u", remote, &wt.branch])
        .status()
        .context("cannot run git")?;
    if !s.success() {
        bail!("the push failed");
    }
    let failed = || {
        if let Some(how) = new.failed {
            println!("termos: ! its checks fail: {how}");
        }
    };
    let Some(route) = &route else {
        failed();
        println!(
            "termos: pushed {}; open a pull request on your forge",
            wt.branch
        );
        return Ok(());
    };
    let follows = Follows::new(&paths.state_dir, wt.path());
    let keep = |pull: &Pull| -> anyhow::Result<()> {
        store.set_pr(wt, &pull.url())?;
        // An open review shows it, and can follow it.
        follows.opened(pull).context("cannot keep it")
    };
    let kind = route.to.kind;
    let link = forge::compare_link(&route.to, &wt.base, &route.from, &wt.branch);
    let Ok(tool) = Tool::find(kind, &route.from.host, &paths.state_dir) else {
        failed();
        println!("termos: open the pull request here: {link}");
        println!(
            "        (with `{}` installed and signed in, TermOS opens it for you)",
            kind.program()
        );
        return Ok(());
    };
    // After a repair the pull request is there, and the push was all it takes.
    // When that cannot be told, the forge says so below.
    if let Ok(Some(pull)) = forge::find(&tool, &route.from, &wt.branch) {
        failed();
        keep(&pull)?;
        println!("termos: pushed; the pull request is there: {}", pull.url());
        println!("        `w` in the review follows its checks and comments");
        return Ok(());
    }
    if fork.is_some_and(known) && !sure_of(route, &pushed.remote)? {
        // The one it had is merged or closed.
        println!("termos: pushed, and no new pull request opened");
        return Ok(());
    }
    if let Some(how) = new.failed {
        // Whoever reads it has to know, not only who opens it.
        println!("termos: ! its checks fail, which the pull request says: {how}");
    }
    let opened = open_pull(wt, new, route)?;
    let Some(text) = opened else {
        if route.is_fork() {
            // `gh` cannot, when the fork belongs to an organisation.
            println!("termos: open it here instead: {link}");
        }
        bail!("{} did not open it", kind.program());
    };
    let pull = text
        .split_whitespace()
        .rev()
        .find_map(|w| Pull::parse(w, kind))
        .filter(|p| p.place.host == route.to.host);
    match pull {
        Some(pull) => {
            keep(&pull)?;
            println!("termos: pull request {}", pull.url());
            println!("        `w` in the review follows its checks and comments");
        }
        None => println!("termos: opened; its address was not among what was printed"),
    }
    Ok(())
}

/// Asks before a pull request is opened in another repository, where others
/// see it.
fn sure_of(r: &Route, remote: &str) -> anyhow::Result<bool> {
    let sure = confirm(&format!("Open it in {}, from {}?", r.to.repo, r.from.repo))?;
    if !sure {
        let set = match r.to.kind {
            forge::Kind::GitHub => format!("gh repo set-default {}", r.from.argument()),
            forge::Kind::GitLab => {
                format!("git config remote.{remote}.glab-resolved-base base")
            }
        };
        println!("termos: `{set}` keeps this project's in {}", r.from.repo);
    }
    Ok(sure)
}

/// Lets `gh` or `glab` open the pull request: what it printed, or `None` when
/// it could not.
fn open_pull(wt: &Worktree, new: &NewPull<'_>, route: &Route) -> anyhow::Result<Option<String>> {
    let kind = route.to.kind;
    let subject = || {
        wt.git(&["log", "-1", "--format=%s"])
            .map(|s| s.trim().to_owned())
            .unwrap_or_default()
    };
    let title = new
        .title
        .map(str::to_owned)
        .or_else(|| (!wt.title.is_empty()).then(|| wt.title.clone()))
        .unwrap_or_else(subject);
    let mut body = worktrees::pr_body(wt);
    if let Some(how) = new.failed {
        body.push_str(&format!("\n\nThe project's checks fail on this: {how}."));
    }
    let program = termos_core::programs::find(kind.program())
        .with_context(|| format!("{} is gone", kind.program()))?;
    let mut c = Command::new(program);
    let to = route.to.argument();
    match kind {
        forge::Kind::GitHub => {
            let head = if route.is_fork() {
                format!("{}:{}", route.from.owner(), wt.branch)
            } else {
                wt.branch.clone()
            };
            c.args(["pr", "create", "--base", &wt.base, "--head", &head])
                .args(["--title", &title, "--body", &body, "--repo", &to]);
        }
        forge::Kind::GitLab => {
            c.args(["mr", "create", "--source-branch", &wt.branch])
                .args(["--target-branch", &wt.base, "--title", &title])
                .args(["--description", &body, "--yes", "--repo", &to]);
            if route.is_fork() {
                c.args(["--head", &route.from.argument()]);
            }
        }
    }
    if new.draft {
        c.arg("--draft");
    }
    // From the main checkout: they run `git status` where they start,
    // and an agent wrote the worktree (D-131). The branches are named.
    let out = c
        .current_dir(&wt.repo)
        .stdin(Stdio::inherit())
        .stderr(Stdio::inherit())
        .output()
        .with_context(|| format!("cannot run {}", kind.program()))?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    print!("{text}");
    Ok(out.status.success().then_some(text))
}

pub(crate) fn confirm(question: &str) -> anyhow::Result<bool> {
    use std::io::{BufRead as _, Write as _};
    if !std::io::stdin().is_terminal() {
        bail!("{question} Pass --yes to answer from a script.");
    }
    print!("{question} [y/N] ");
    std::io::stdout().flush().ok();
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    Ok(matches!(line.trim(), "y" | "Y" | "yes"))
}

/// What a new worktree is for, asked on a terminal; Enter alone: nothing.
fn ask_task() -> anyhow::Result<Option<String>> {
    use std::io::{BufRead as _, Write as _};
    if !std::io::stdin().is_terminal() {
        return Ok(None);
    }
    print!("What is the task? It names the worktree, and its agent starts with it: ");
    std::io::stdout().flush().ok();
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    Ok(Some(line.trim().to_owned()).filter(|t| !t.is_empty()))
}

/// Brings the changes not committed in `cwd`'s checkout into the new
/// worktree: when asked to, or when the user says so on a terminal.
fn offer_changes(store: &Store, cwd: &Path, wt: &Worktree, asked: bool) -> anyhow::Result<()> {
    if !asked {
        // In a worktree an agent works in, git as TermOS runs it there.
        let any = match store.containing(cwd).filter(Worktree::active) {
            Some(w) => changes::of(&w)?.uncommitted,
            None => worktrees::has_changes(cwd),
        };
        if !any {
            return Ok(());
        }
        if !std::io::stdin().is_terminal() {
            println!(
                "termos: the changes not committed here are not in it (`--with-changes` copies them)"
            );
            return Ok(());
        }
        if !confirm(
            "There are changes not committed here. Copy them into the worktree? They stay here too.",
        )? {
            return Ok(());
        }
    }
    match worktrees::bring_changes(store, cwd, wt) {
        Ok(b) => {
            if b.changed + b.new == 0 {
                println!("termos: there were no changes to copy");
            } else {
                println!(
                    "termos: copied the changes: {} changed, {} new",
                    b.changed, b.new
                );
                if b.returns {
                    println!(
                        "termos: they are here as well: before you merge the worktree back, take them out here (`git stash -u`)"
                    );
                }
            }
            if !b.left.is_empty() {
                println!(
                    "termos: nothing is copied from repositories inside: {}",
                    b.left.join(", ")
                );
            }
            for f in &b.failed {
                println!("termos: not copied: {f}");
            }
        }
        // The worktree is there, only without them.
        Err(e) => eprintln!("termos: {e}"),
    }
    Ok(())
}

/// Asks the TermOS session this runs in to open the worktree.
fn open_in_termos(wt: &Worktree, how: &str) -> anyhow::Result<()> {
    if wt.state != State::Active {
        bail!("{} is {}", wt.name, wt.state.name());
    }
    crate::tos::run_here(&format!("{how} {}", wt.name)).with_context(|| {
        format!(
            "cannot open {} in TermOS; run this in a TermOS pane, or open it with `worktree.open {}`",
            wt.name, wt.name
        )
    })
}
