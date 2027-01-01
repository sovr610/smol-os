// SPDX-License-Identifier: GPL-3.0-or-later
//! The windows the shell opens from crates it does not depend on
//! (ARCHITECTURE.md §4): agent windows and audit logs (termos-ai) and the
//! command center (termos-center, D-093), which share the journal and the
//! list of agents made here.

use std::sync::Arc;

use termos_ai::ui::AgentLauncher;
use termos_center::data::{Gather, Live};
use termos_core::agents::{Agents, Answer, Row};
use termos_core::app::WorktreeLayout;
use termos_core::app::{AccountInfo, App, HelperAsk, LaunchContext, LaunchKind, Launcher};
use termos_core::config::Config;
use termos_core::config::worktrees::WorktreeAgent;
use termos_core::journal::Journal;
use termos_devkit::accounts::Accounts;
use termos_devkit::changes::Since;
use termos_devkit::checkout::Own;
use termos_devkit::cli_agents::Tool;
use termos_devkit::review_app::ReviewApp;
use termos_devkit::turns_app::TurnsApp;
use termos_devkit::worktrees::{ProjectSettings, Repo, Store, Worktree};
use termos_harness::plans_app::PlansApp;
use termos_harness::queue::Plans;

/// The checkout `dir` is in. The desktop waits for this, so not long: a
/// network folder that is gone, or a pipe where git expects a file, would
/// hold up every window.
fn find_soon(dir: &std::path::Path) -> Result<Own, String> {
    let (tx, rx) = std::sync::mpsc::channel();
    let at = dir.to_owned();
    std::thread::spawn(move || {
        let _ = tx.send(Own::find(&at));
    });
    match rx.recv_timeout(std::time::Duration::from_secs(2)) {
        Ok(found) => found.map_err(|e| e.to_string()),
        Err(_) => Err(format!("{}: git does not answer there", dir.display())),
    }
}

/// The worktree `name` (in the repository `ctx.cwd` is in, else the only
/// one so named), or with no name the one `ctx.cwd` is in; active.
fn find_worktree(name: &str, ctx: &LaunchContext<'_>) -> Result<Worktree, String> {
    let store = Store::new(&ctx.paths.data_dir, &ctx.config.worktrees);
    let folder = std::path::Path::new(name);
    let wt = if folder.is_absolute() {
        store
            .containing(folder)
            .ok_or_else(|| format!("{name} is not in a worktree TermOS made"))?
    } else if name.is_empty() {
        ctx.cwd
            .and_then(|d| store.containing(d))
            .ok_or("this pane is not in a worktree; name one (`termos worktree list`)")?
    } else {
        let repo = ctx.cwd.and_then(|d| Repo::find(d).ok());
        store.get(repo.as_ref(), name).map_err(|e| e.to_string())?
    };
    if !wt.active() {
        return Err(format!(
            "{} is {}; `termos worktree restore {}` first",
            wt.name,
            wt.state.name(),
            wt.name
        ));
    }
    Ok(wt)
}

/// Every launched window of the `termos` binary.
pub(crate) struct Windows {
    pub(crate) agents: AgentLauncher,
    pub(crate) journal: Arc<Journal>,
    pub(crate) list: Agents,
    pub(crate) answers: crate::answers::Answers,
    pub(crate) paths: termos_core::paths::Paths,
    pub(crate) config_file: std::path::PathBuf,
    /// The harness's plans, which outlive their windows (D-179).
    pub(crate) plans: Plans,
    /// The page for browsers (D-184).
    pub(crate) web: termos_web::Web,
    /// The model that is being downloaded: it outlives the start page.
    pub(crate) downloads: termos_center::downloads::Downloads,
}

/// `ctx` with other settings.
fn with_config<'a>(ctx: &LaunchContext<'a>, config: &'a Config) -> LaunchContext<'a> {
    LaunchContext { config, ..*ctx }
}

impl Windows {
    /// The start page: the ways to an AI agent (D-153).
    fn start(&self, ctx: &LaunchContext<'_>) -> termos_center::start::StartPage {
        let (secrets, _, config_file, home) = self.agents.shared(ctx);
        let live = crate::start_page::Live {
            paths: ctx.paths.clone(),
            config_file: config_file.unwrap_or_else(|| ctx.paths.config_file()),
            secrets,
            downloads: self.downloads.clone(),
            socket: ctx.socket.map(std::path::Path::to_owned),
        };
        let dir = ctx.cwd.map(std::path::Path::to_owned).or(home);
        let downloads = self.downloads.clone();
        termos_center::start::StartPage::open(Arc::new(live), downloads, dir)
    }

    /// The harness for the window's folder (D-100), with the agents'
    /// secrets, the CLIs through their shims, and worktrees (D-113).
    fn harness(&self, ctx: &LaunchContext<'_>) -> Result<termos_harness::runner::Harness, String> {
        termos_harness::runner::Harness::start(self.harness_context(ctx))
            .map_err(|e| format!("cannot start the harness: {e}"))
    }

    fn harness_context(&self, ctx: &LaunchContext<'_>) -> termos_harness::runner::Context {
        let (secrets, helper, config_file, home) = self.agents.shared(ctx);
        let project = ctx
            .cwd
            .map(std::path::Path::to_owned)
            .or_else(|| home.clone())
            .unwrap_or_else(|| std::path::PathBuf::from("."));
        let settings = config_file
            .clone()
            .unwrap_or_else(|| ctx.paths.config_file());
        let record_dir = ctx.config.record.folder(&settings);
        termos_harness::runner::Context {
            api: Some(termos_harness::backends::ApiContext {
                agents: ctx.config.agents.clone(),
                secrets,
                paths: ctx.paths.clone(),
                helper,
                record_dir: record_dir.clone(),
                config_file,
                home,
                journal: Some(Arc::clone(&self.journal)),
            }),
            config: ctx.config.clone(),
            programs: Arc::new(crate::harness_cmd::ShimPrograms {
                paths: ctx.paths.clone(),
                record_dir,
            }),
            state_dir: ctx.paths.state_dir.clone(),
            data_dir: Some(ctx.paths.data_dir.clone()),
            sandbox: None,
            list: Some(self.list.clone()),
            plans: Some(self.plans.clone()),
            journal: Some(Arc::clone(&self.journal)),
            project,
        }
    }

    /// Plans that wait start by themselves from now on, and what needs the user
    /// is told on `socket`'s desktops.
    pub(crate) fn serve_plans(self: &Arc<Self>, socket: &std::path::Path) {
        let me = Arc::downgrade(self);
        self.plans.can_run(Arc::new(move |project| {
            let me = me.upgrade().ok_or("TermOS is ending")?;
            let file = me.config_file.clone();
            let config = Config::load(&file).map_err(|e| format!("the settings: {e}"))?;
            Ok(me.harness_context(&LaunchContext {
                config: &config,
                paths: &me.paths,
                cwd: Some(project),
                socket: None,
                session: "",
            }))
        }));
        let socket = socket.to_owned();
        self.plans.tells(Arc::new(move |text, needed| {
            let socket = socket.clone();
            // The desktop may be waiting for who tells it.
            std::thread::spawn(move || {
                let level = if needed { "warn" } else { "info" };
                let params = serde_json::json!({ "text": text, "level": level, "outside": needed });
                let said = crate::runtime().map(|rt| {
                    rt.block_on(crate::control_call(&socket, "notify.send", Some(params)))
                });
                if !matches!(said, Ok(Ok(_))) {
                    tracing::warn!("harness: nobody was told of a plan");
                }
            });
        }));
        if let Err(e) = self.plans.serve() {
            tracing::warn!("harness: no plan starts by itself: {e}");
        }
    }
}

impl Launcher for Windows {
    fn open(
        &self,
        kind: LaunchKind,
        arg: &str,
        ctx: &LaunchContext<'_>,
    ) -> Result<Box<dyn App>, String> {
        match kind {
            LaunchKind::Center => {
                let socket = ctx.socket.map(std::path::Path::to_owned);
                let journal = Arc::clone(&self.journal);
                let paths = ctx.paths.clone();
                let config = ctx.config.clone();
                let sessions = crate::background::ClaudeSessions {
                    paths: paths.clone(),
                    termos: crate::coding_agents::termos_exe().ok(),
                };
                let center = termos_center::CommandCenter::open(
                    Box::new(move || {
                        Box::new(Live::new(socket, journal, paths, config)) as Box<dyn Gather>
                    }),
                    &self.list,
                );
                Ok(Box::new(center.with_sessions(Arc::new(sessions))))
            }
            LaunchKind::AgentDays => Ok(Box::new(termos_center::days_app::DaysApp::open(
                ctx.paths.clone(),
                ctx.config.clone(),
            ))),
            LaunchKind::Usage => {
                let paths = ctx.paths.clone();
                let journal = Arc::clone(&self.journal);
                Ok(Box::new(termos_center::usage::UsageApp::open(Box::new(
                    move || {
                        Box::new(termos_center::usage_data::LiveUsage::new(paths, journal))
                            as Box<dyn termos_center::usage::UsageSource>
                    },
                ))))
            }
            LaunchKind::Packages => {
                let backend = termos_devkit::packages::System {
                    data_dir: ctx.paths.data_dir.clone(),
                    termos: std::env::current_exe()
                        .map_err(|e| format!("cannot find the termos program: {e}"))?,
                };
                Ok(Box::new(termos_devkit::packages_app::PackagesApp::open(
                    std::sync::Arc::new(backend),
                    None,
                )))
            }
            LaunchKind::Remote => Ok(Box::new(termos_web::window::RemoteWindow::new(
                self.web.clone(),
                self.config_file.clone(),
                Arc::new(termos_web::window::ask_tailscale),
            ))),
            LaunchKind::Harness => {
                let h = self.harness(ctx)?;
                Ok(Box::new(termos_harness::app::HarnessApp::open(h, arg)))
            }
            LaunchKind::Plans => Ok(Box::new(PlansApp::open(self.plans.clone()))),
            LaunchKind::PlanShow => {
                let h = self.plans.get(arg).ok_or("that plan does not run here")?;
                Ok(Box::new(termos_harness::app::HarnessApp::show(h)))
            }
            LaunchKind::HarnessBest => {
                let (spec, prompt) = arg.trim().split_once(char::is_whitespace).ok_or(
                    "`harness.best` needs the backends and a prompt: claude:2,codex:1 add retries",
                )?;
                let spec = termos_harness::runner::best::parse_spec(spec, ctx.config)?;
                let h = self.harness(ctx)?;
                Ok(Box::new(termos_harness::app::HarnessApp::open_best(
                    h,
                    prompt.trim(),
                    spec,
                )))
            }
            LaunchKind::WorktreeReview => {
                let wt = find_worktree(arg, ctx)?;
                Ok(Box::new(ReviewApp::open(wt, None, &ctx.paths.state_dir)))
            }
            LaunchKind::Undo => {
                let dir = if arg.is_empty() {
                    ctx.cwd.ok_or("which folder? `undo.open FOLDER`")?
                } else {
                    std::path::Path::new(arg)
                };
                let own = find_soon(dir)?;
                Ok(Box::new(TurnsApp::open(
                    &own,
                    &ctx.paths.state_dir,
                    ctx.config.agents.undo_days,
                    crate::undo_cmd::titles(ctx.paths, ctx.config),
                    Some(crate::undo_cmd::ask_servers()),
                )))
            }
            LaunchKind::Review | LaunchKind::ReviewSince | LaunchKind::ReviewTurn => {
                let (base, dir) = match kind {
                    LaunchKind::Review | LaunchKind::ReviewTurn => (None, arg),
                    _ => match arg.split_once(char::is_whitespace) {
                        Some((b, d)) => (Some(b), d.trim()),
                        None => (Some(arg), ""),
                    },
                };
                let dir = if dir.is_empty() {
                    ctx.cwd.ok_or("which folder? `review.open FOLDER`")?
                } else {
                    std::path::Path::new(dir)
                };
                let since = match kind {
                    LaunchKind::ReviewTurn => Some(Since::LastTurn),
                    _ => base.map(|b| Since::Branch(b.to_owned())),
                };
                let state = &ctx.paths.state_dir;
                let store = Store::new(&ctx.paths.data_dir, &ctx.config.worktrees);
                if let Some(wt) = store.containing(dir).filter(Worktree::active) {
                    return Ok(Box::new(ReviewApp::open(wt, since, state)));
                }
                let own = find_soon(dir)?;
                Ok(Box::new(ReviewApp::open_own(own, since, state)))
            }
            LaunchKind::Start if arg == "local" => Ok(Box::new(self.start(ctx).for_codex())),
            LaunchKind::Start => Ok(Box::new(self.start(ctx))),
            // A downloaded model needs no settings. Who has nothing that could
            // answer gets the ways to something.
            LaunchKind::Agent | LaunchKind::AgentResume => {
                let profile = match arg {
                    p if kind == LaunchKind::Agent && !p.is_empty() => p,
                    _ => &ctx.config.agents.default_profile,
                };
                let agents = crate::local_provider::soon(ctx.config, profile);
                let Some(agents) = agents else {
                    if kind == LaunchKind::Agent {
                        return Ok(Box::new(self.start(ctx)));
                    }
                    return self.agents.open(kind, arg, ctx);
                };
                let mut config = ctx.config.clone();
                config.agents = agents;
                self.agents.open(kind, arg, &with_config(ctx, &config))
            }
            LaunchKind::AgentWith => {
                // The start page may have just written it into the file, and
                // the desktop has not read that yet.
                let (_, _, file, _) = self.agents.shared(ctx);
                let file = file.unwrap_or_else(|| ctx.paths.config_file());
                let mut config = Config::load(&file).unwrap_or_else(|_| ctx.config.clone());
                let provider = arg.split_whitespace().next().unwrap_or_default();
                config.agents = crate::local_provider::named(&config, provider);
                self.agents.open(kind, arg, &with_config(ctx, &config))
            }
            _ => self.agents.open(kind, arg, ctx),
        }
    }

    fn ask_helper(&self, ask: &HelperAsk) -> Result<String, String> {
        let who = ask.cli.as_deref().unwrap_or("a program");
        self.plans.ask_helper(&termos_harness::helper::Wanted {
            who: format!("{who} in {}", ask.place),
            cli: ask.cli.clone(),
            pane: ask.pane.0,
            boxed: ask.boxed,
            to: ask.to.clone(),
            kind: ask.kind.clone(),
            title: ask.title.clone(),
            prompt: ask.prompt.clone(),
            folder: ask.folder.clone(),
            within: ask.within.clone(),
        })
    }

    fn wait_for_helper(
        &self,
        pane: termos_core::ids::PaneId,
        id: &str,
        limit: std::time::Duration,
    ) -> Result<serde_json::Value, String> {
        self.plans.wait_for_helper(pane.0, id, limit)
    }

    fn worktree(&self, name: &str, ctx: &LaunchContext<'_>) -> Result<WorktreeLayout, String> {
        let wt = find_worktree(name, ctx)?;
        let settings = ProjectSettings::load(&wt).map_err(|e| e.to_string())?;
        let agent = match ctx.config.worktrees.agent {
            WorktreeAgent::Auto => Tool::ALL
                .into_iter()
                .find(|t| crate::coding_agents::program_of(ctx.paths, *t).is_some())
                .map(|t| t.name().to_owned()),
            WorktreeAgent::None => None,
            other => Some(other.name().to_owned()),
        };
        // The repository's own commands (D-131).
        let trusted = crate::trust_cmd::worktree_trusted(ctx.paths, &wt);
        let note = (!trusted && !settings.servers.is_empty()).then(|| {
            format!(
                "{}'s servers were not started: this repository's commands are not trusted (`termos trust` there)",
                wt.name
            )
        });
        Ok(WorktreeLayout {
            task: wt.title,
            name: wt.name,
            path: wt.path,
            agent,
            servers: if trusted {
                settings.servers
            } else {
                Vec::new()
            },
            note,
        })
    }

    fn project_opens(
        &self,
        root: &std::path::Path,
        what: &termos_core::trust::Opens,
        ctx: &LaunchContext<'_>,
    ) -> Option<bool> {
        match termos_devkit::trust::opening(Some(&ctx.paths.data_dir), root, what) {
            Some(c) => (!c.unanswered()).then(|| c.allowed()),
            // It changed since it was found: nothing to say yes to.
            None => Some(false),
        }
    }

    fn boxes_ended(&self, record: Option<&str>) -> Vec<String> {
        crate::window_box::ended(&self.paths, record)
    }

    fn note_answer(&self, row: &Row, answer: Answer) -> Result<(), String> {
        self.answers.note(row, answer)
    }

    fn checks_running(&self, dir: &std::path::Path, ctx: &LaunchContext<'_>) -> Option<String> {
        crate::check_cmd::running(ctx.paths, dir)
    }

    fn worktree_env(
        &self,
        dir: &std::path::Path,
        ctx: &LaunchContext<'_>,
    ) -> Vec<(String, String)> {
        Store::new(&ctx.paths.data_dir, &ctx.config.worktrees)
            .containing(dir)
            .map(|w| w.env())
            .unwrap_or_default()
    }

    fn accounts(&self, ctx: &LaunchContext<'_>) -> Vec<AccountInfo> {
        let Ok(all) = Accounts::load(&ctx.paths.data_dir) else {
            return Vec::new();
        };
        Tool::ALL
            .into_iter()
            .flat_map(|tool| {
                let active = all.active(tool).name;
                let installed = crate::coding_agents::program_of(ctx.paths, tool).is_some();
                all.list(tool).into_iter().map(move |a| AccountInfo {
                    cli: tool.name().to_owned(),
                    cli_title: tool.title().to_owned(),
                    title: a.title(),
                    active: a.name == active,
                    installed,
                    name: a.name,
                })
            })
            .collect()
    }

    fn local_models(&self, ctx: &LaunchContext<'_>) -> Vec<String> {
        crate::local_provider::models_soon(ctx.config).unwrap_or_default()
    }

    fn use_account(
        &self,
        cli: &str,
        name: &str,
        ctx: &LaunchContext<'_>,
    ) -> Result<String, String> {
        let tool = Tool::from_name(cli).ok_or_else(|| format!("no accounts for {cli}"))?;
        let mut all = Accounts::load(&ctx.paths.data_dir).map_err(|e| e.to_string())?;
        let a = all.use_account(tool, name).map_err(|e| e.to_string())?;
        Ok(format!(
            "{}: {} is in use for new windows",
            tool.title(),
            a.title()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use termos_core::paths::Paths;
    use termos_render::grid::{Grid, Rect};

    /// The title of what opens for `kind`, and what it shows once `ready` is
    /// there.
    fn opened(desktop: &str, file: &str, kind: LaunchKind, arg: &str, ready: &str) -> String {
        let dir = tempfile::tempdir().expect("tempdir");
        let at = |name: &str| dir.path().join(name);
        let paths = Paths {
            config_dir: at("config"),
            state_dir: at("state"),
            runtime_dir: at("run"),
            data_dir: at("data"),
        };
        std::fs::write(at("config.toml"), file).expect("write");
        // Never this machine's own models.
        let none = format!("[models]\ncache = {:?}\n", at("models"));
        let config = Config::parse(&format!("{none}{desktop}"), &at("config.toml"));
        let journal = Arc::new(Journal::new(&paths.state_dir, 1));
        let list = Agents::default();
        let windows = Windows {
            agents: AgentLauncher::new(None, Some(at("config.toml")), None),
            answers: crate::answers::Answers::new(paths.state_dir.clone(), Arc::clone(&journal)),
            journal,
            paths: paths.clone(),
            list,
            web: termos_web::Web::new(dir.path().join("web"), "test", Agents::default()),
            plans: Plans::new(&paths.state_dir),
            config_file: at("config.toml"),
            downloads: termos_center::downloads::Downloads::default(),
        };
        let ctx = LaunchContext {
            config: &config.expect("a config"),
            paths: &paths,
            cwd: Some(dir.path()),
            socket: None,
            session: "main",
        };
        let mut app = windows.open(kind, arg, &ctx).expect("a window");
        let until = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            let mut grid = Grid::new(70, 24);
            let theme = termos_render::theme::Theme::default();
            termos_core::app::render_app(app.as_mut(), &theme, &mut grid, Rect::new(0, 0, 70, 24));
            let text = grid.to_text();
            if text.contains(ready) {
                return app.title();
            }
            assert!(std::time::Instant::now() < until, "no {ready:?} on\n{text}");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    const LAB: &str = "[agents.providers.lab]\nkind = \"openai-compatible\"\nbase-url = \"http://127.0.0.1:9/v1\"\n";

    /// Every way to TermOS's agent comes here: prefix `a`, the menu, the
    /// wallpaper, the command center, a question about a command.
    #[test]
    fn who_has_no_provider_gets_the_start_page() {
        let open = |config: &str, ready: &str| opened(config, "", LaunchKind::Agent, "", ready);
        assert_eq!(open("", "Three ways to an AI agent"), "AI: get started");
        let router = "[agents.providers.box]\nkind = \"local\"\n";
        assert_eq!(open(router, "Three ways to an AI agent"), "AI: get started");
        assert!(open(LAB, "Pick a model from lab").starts_with("Agent"));
        // One that was resumed is somewhere else.
        let kind = LaunchKind::AgentResume;
        opened("", "", kind, "", "Resume a conversation");
    }

    /// "Codex on a local model" where there is none, or more than one (D-160).
    #[test]
    fn who_wants_codex_on_a_model_gets_the_page_for_it() {
        let ready = "Codex needs a model. There is none on this computer yet.";
        let title = opened("", "", LaunchKind::Start, "local", ready);
        assert_eq!(title, "AI: get started");
    }

    /// The start page has written the provider, and the desktop has not read
    /// the file again yet.
    #[test]
    fn what_was_just_written_is_known() {
        let ready = "Pick a model from lab";
        opened("", LAB, LaunchKind::AgentWith, "lab", ready);
        opened(
            "",
            LAB,
            LaunchKind::AgentWith,
            "gone",
            "no provider named gone",
        );
    }
}
