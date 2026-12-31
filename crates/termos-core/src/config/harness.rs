// SPDX-License-Identifier: GPL-3.0-or-later
//! `[harness]`: the coding harness (M11c, D-096, D-099, D-100).
//!
//! A plan is made of typed tasks; each task type goes to a tier
//! (frontier, balanced, fast), and each backend (Claude Code, Codex CLI,
//! an API provider through TermOS's agent) says which model fills each
//! tier. No model is named here: the user fills the tiers.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Deserializer, Serialize};

use super::agents::SandboxMode;
use crate::hosts::HostRule;

/// The kinds of task a plan is made of.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum TaskKind {
    Planning,
    Coding,
    Review,
    Tests,
    Search,
    SmallEdits,
    Docs,
}

impl TaskKind {
    pub const ALL: [Self; 7] = [
        Self::Planning,
        Self::Coding,
        Self::Review,
        Self::Tests,
        Self::Search,
        Self::SmallEdits,
        Self::Docs,
    ];

    /// The name in settings and plans (`small-edits`).
    pub fn name(self) -> &'static str {
        match self {
            Self::Planning => "planning",
            Self::Coding => "coding",
            Self::Review => "review",
            Self::Tests => "tests",
            Self::Search => "search",
            Self::SmallEdits => "small-edits",
            Self::Docs => "docs",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|k| k.name() == name.trim().to_ascii_lowercase().replace('_', "-"))
    }

    /// What it is for, as the planner is told.
    pub fn describe(self) -> &'static str {
        match self {
            Self::Planning => {
                "designing an approach or breaking down a hard problem, without changing files"
            }
            Self::Coding => "writing or changing code for a feature or a fix",
            Self::Review => "reviewing changes or code for bugs and risks, without changing files",
            Self::Tests => "writing or fixing tests, and running them",
            Self::Search => {
                "finding where things are and how they work in the codebase, without changing files"
            }
            Self::SmallEdits => {
                "a small, well-defined change: a rename, a config value, a one-line fix"
            }
            Self::Docs => "writing or updating documentation and comments",
        }
    }

    /// Whether tasks of this kind change files (and so run one at a time).
    pub fn writes(self) -> bool {
        matches!(
            self,
            Self::Coding | Self::Tests | Self::SmallEdits | Self::Docs
        )
    }

    /// The tier the research guide suggests (docs/model-guide.md): the
    /// strongest models where mistakes cost most (deciding the approach,
    /// catching bugs), a balanced one for the bulk of the code, fast ones
    /// for reading around and small, clear changes.
    pub fn default_tier(self) -> Tier {
        match self {
            Self::Planning | Self::Review => Tier::Frontier,
            Self::Coding | Self::Tests => Tier::Balanced,
            Self::Search | Self::SmallEdits | Self::Docs => Tier::Fast,
        }
    }
}

/// Whether agents in windows may hand a task to another CLI (`delegate_task`,
/// D-179).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Helpers {
    /// The user is asked for each.
    #[default]
    Ask,
    /// Without a question; those that TermOS keeps in a sandbox still ask.
    Allow,
    Off,
}

/// How capable (and costly) a model a task gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Tier {
    Frontier,
    Balanced,
    Fast,
}

impl Tier {
    pub const ALL: [Self; 3] = [Self::Frontier, Self::Balanced, Self::Fast];

    pub fn name(self) -> &'static str {
        match self {
            Self::Frontier => "frontier",
            Self::Balanced => "balanced",
            Self::Fast => "fast",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|t| t.name() == name.trim())
    }
}

/// What runs a backend's tasks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum BackendKind {
    /// Claude Code, headless (`claude -p`), under the user's plan.
    Claude,
    /// Codex CLI, headless (`codex exec`), under the user's plan.
    Codex,
    /// TermOS's own agent with a provider from `[agents.providers]`.
    Api,
}

/// The model for each tier; an unset tier uses the backend's default.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct TierModels {
    pub frontier: Option<String>,
    pub balanced: Option<String>,
    pub fast: Option<String>,
}

impl TierModels {
    pub fn get(&self, tier: Tier) -> Option<&str> {
        match tier {
            Tier::Frontier => self.frontier.as_deref(),
            Tier::Balanced => self.balanced.as_deref(),
            Tier::Fast => self.fast.as_deref(),
        }
        .filter(|m| !m.trim().is_empty())
    }

    pub fn is_empty(&self) -> bool {
        Tier::ALL.iter().all(|t| self.get(*t).is_none())
    }
}

/// `[harness.backends.<name>]`. `claude` and `codex` exist without one;
/// every provider under `[agents.providers]` is an API backend of the
/// same name.
#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct BackendConfig {
    /// Default: `claude` and `codex` by name, else `api`.
    pub kind: Option<BackendKind>,
    /// Claude Code and Codex: the account (default: the one in use).
    pub account: Option<String>,
    /// API: the provider (default: the backend's name).
    pub provider: Option<String>,
    /// The model behind each tier.
    pub models: TierModels,
    /// Never used while set.
    pub disabled: bool,
}

/// `[harness.routes]`: a task type's tier, and optionally the backends to
/// try, in order (`coding = "balanced"` or
/// `review = { tier = "frontier", backends = ["codex", "claude"] }`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum RouteConfig {
    Tier(Tier),
    Full {
        tier: Tier,
        #[serde(default)]
        backends: Vec<String>,
    },
}

impl RouteConfig {
    pub fn tier(&self) -> Tier {
        match self {
            Self::Tier(t) | Self::Full { tier: t, .. } => *t,
        }
    }

    pub fn backends(&self) -> &[String] {
        match self {
            Self::Tier(_) => &[],
            Self::Full { backends, .. } => backends,
        }
    }
}

/// Which addresses the harness's Claude Code reaches, with all that it starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ClaudeNetwork {
    /// What it needs, and what the user allowed. The log names the others.
    #[default]
    Listed,
    /// All of them, and the log names those that are in no list.
    Record,
    /// All of them.
    Open,
}

/// `[harness]`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct HarnessConfig {
    /// Backends in the order they are tried (default: Claude Code, Codex,
    /// then the API backends: subscriptions first, D-099).
    pub order: Vec<String>,
    /// The backend that makes plans (default: the planning route's).
    pub planner: Option<String>,
    /// Try the next backend when one fails or reaches its plan limit.
    pub fallback: bool,
    /// When a CLI's plan limit is reached and no other backend can take the
    /// task: wait until it resets, if that is within a day, and go on (D-179).
    /// `false`: the task fails.
    pub wait_for_limits: bool,
    /// Reviews go first to a backend other than the one that wrote the
    /// code they review (models favour their own work; docs/model-guide.md).
    pub cross_review: bool,
    /// Plans of at most this many tasks start without approval (0: always
    /// ask).
    pub auto_run: usize,
    /// Tasks that may run at the same time: read-only ones, and in
    /// worktrees editing ones too.
    pub parallel: usize,
    /// In a git repository, each editing task runs in a worktree of its
    /// own, merged into the plan's branch, which is reviewed at the end
    /// (D-113). `false`: tasks edit the project in place, one at a time.
    pub worktrees: bool,
    /// The most tasks a plan may have.
    pub max_tasks: usize,
    /// US dollars the API backends may spend on one plan (0: no limit).
    /// Subscriptions have no per-token cost.
    pub budget_usd: f64,
    /// Minutes a task may run before it is stopped.
    pub task_minutes: u64,
    /// Talk with Claude Code and Codex while they work on a task: they read what
    /// the user tells them, and can ask (D-176). `false`: each gets its task and
    /// is on its own.
    pub talk: bool,
    /// Minutes that a question of an agent in a plan waits for the user in the
    /// command center; then it is refused (0: it is refused at once). The agent's
    /// own time stands still meanwhile (D-176).
    #[serde(deserialize_with = "de_ask_minutes")]
    pub ask_minutes: u64,
    /// Whether an agent in a window may hand a task to Claude Code or Codex.
    pub helpers: Helpers,
    /// Commands the agents may run without asking, besides the project's
    /// build, test and lint tasks (patterns; `*` matches anything).
    pub allow_commands: Vec<String>,
    /// Allow the project's own build, test and lint tasks (`termos task`).
    pub allow_project_tasks: bool,
    /// Run the project's checks (lint, tests) on what a task changed before
    /// it is merged, and give what fails back to the agent (M14d).
    pub checks: bool,
    /// How often the checks may run on one task. After the last failure its
    /// work is merged into the plan's branch and marked.
    #[serde(deserialize_with = "de_rounds")]
    pub check_rounds: u32,
    /// Minutes the checks of one task may run before they are stopped.
    #[serde(deserialize_with = "de_minutes")]
    pub check_minutes: u64,
    /// Claude Code's own sandbox for the commands of tasks that change
    /// files. `auto`: where it works; elsewhere the project's own commands
    /// need the user's yes. `required`: Claude Code gets no such task
    /// without it.
    pub claude_sandbox: SandboxMode,
    /// Hosts its commands may reach (none without this), and Claude Code
    /// itself besides those it needs ([`ClaudeNetwork`]).
    #[serde(deserialize_with = "de_hosts")]
    pub claude_hosts: Vec<String>,
    /// Folders its commands may write to besides the project (build
    /// caches). They have to exist.
    #[serde(deserialize_with = "de_folders")]
    pub claude_writable: Vec<PathBuf>,
    /// TermOS's sandbox around all of Claude Code, its hooks, servers and
    /// file tools (D-159, Linux). `auto`: where it works; `required`: Claude
    /// Code gets no task without it.
    pub claude_box: SandboxMode,
    /// Where Claude Code can go in that sandbox (D-168).
    pub claude_network: ClaudeNetwork,
    /// Variables that look like secrets and that Claude Code and its commands
    /// get all the same. The others do not reach its commands, nor in the
    /// box anything it starts.
    #[serde(deserialize_with = "de_variables")]
    pub claude_env: Vec<String>,
    pub backends: BTreeMap<String, BackendConfig>,
    pub routes: BTreeMap<TaskKind, RouteConfig>,
}

impl Default for HarnessConfig {
    fn default() -> Self {
        Self {
            order: Vec::new(),
            planner: None,
            fallback: true,
            wait_for_limits: true,
            cross_review: true,
            auto_run: 0,
            parallel: 3,
            worktrees: true,
            max_tasks: 8,
            budget_usd: 0.0,
            task_minutes: 30,
            talk: true,
            ask_minutes: 15,
            helpers: Helpers::Ask,
            allow_commands: Vec::new(),
            allow_project_tasks: true,
            checks: true,
            check_rounds: 3,
            check_minutes: 15,
            claude_sandbox: SandboxMode::Auto,
            claude_hosts: Vec::new(),
            claude_writable: Vec::new(),
            claude_box: SandboxMode::Auto,
            claude_network: ClaudeNetwork::Listed,
            claude_env: Vec::new(),
            backends: BTreeMap::new(),
            routes: BTreeMap::new(),
        }
    }
}

impl HarnessConfig {
    /// A task type's tier: the route's, else the default.
    pub fn tier(&self, kind: TaskKind) -> Tier {
        self.routes
            .get(&kind)
            .map_or_else(|| kind.default_tier(), RouteConfig::tier)
    }
}

fn de_rounds<'de, D: Deserializer<'de>>(d: D) -> Result<u32, D::Error> {
    match u32::deserialize(d)? {
        0 => Err(serde::de::Error::custom(
            "check-rounds is at least 1 (`checks = false` turns the checks off)",
        )),
        n => Ok(n),
    }
}

fn de_ask_minutes<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    // A day. More is as good as no end, which a plan must not have.
    const MOST: u64 = 24 * 60;
    match u64::deserialize(d)? {
        n if n > MOST => Err(serde::de::Error::custom(format!(
            "ask-minutes is at most {MOST} (a day); 0 refuses at once"
        ))),
        n => Ok(n),
    }
}

fn de_minutes<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    match u64::deserialize(d)? {
        0 => Err(serde::de::Error::custom("check-minutes is at least 1")),
        n => Ok(n),
    }
}

/// Claude Code does not start with a value in its settings that it cannot
/// read, so what is no host is refused here, where the message has a line.
pub(super) fn de_hosts<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    let hosts = Vec::<String>::deserialize(d)?;
    match hosts.iter().find(|h| HostRule::parse(h).is_err()) {
        Some(h) => Err(serde::de::Error::custom(format!(
            "{h:?} is not a host's name (`example.com`, `*.example.com` or `example.com:8080`, without `https://`)"
        ))),
        None => Ok(hosts),
    }
}

/// Names only: who writes `NAME=value` here has put a secret into the file.
fn de_variables<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    let names = Vec::<String>::deserialize(d)?;
    match names.iter().position(|n| !is_variable(n)) {
        // Not what it is: it can be a secret.
        Some(i) => Err(serde::de::Error::custom(format!(
            "entry {} is not the name of a variable (`GITHUB_TOKEN`, without its value)",
            i + 1
        ))),
        None => Ok(names),
    }
}

fn is_variable(n: &str) -> bool {
    n.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn de_folders<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<PathBuf>, D::Error> {
    let folders = Vec::<PathBuf>::deserialize(d)?;
    match folders
        .iter()
        .find(|f| !f.is_absolute() && !f.starts_with("~"))
    {
        Some(f) => Err(serde::de::Error::custom(format!(
            "{} is not a whole path (`/…` or `~/…`)",
            f.display()
        ))),
        None => Ok(folders),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Deserialize)]
    struct Wrap {
        harness: HarnessConfig,
    }

    #[test]
    fn settings_parse() {
        let w: Wrap = toml::from_str(
            r#"
[harness]
order = ["codex", "claude", "openrouter"]
budget-usd = 1.5
allow-commands = ["make check"]
[harness.backends.claude]
account = "work"
models = { frontier = "fixture-big", fast = "fixture-small" }
[harness.backends.openrouter]
models.balanced = "fixture/coder"
[harness.routes]
coding = "frontier"
review = { tier = "frontier", backends = ["codex"] }
"#,
        )
        .expect("parses");
        let h = w.harness;
        assert_eq!(h.order, ["codex", "claude", "openrouter"]);
        assert_eq!(h.tier(TaskKind::Coding), Tier::Frontier);
        assert_eq!(h.tier(TaskKind::Search), Tier::Fast, "the default");
        assert_eq!(h.routes[&TaskKind::Review].backends(), ["codex"]);
        let claude = &h.backends["claude"];
        assert_eq!(claude.account.as_deref(), Some("work"));
        assert_eq!(claude.models.get(Tier::Fast), Some("fixture-small"));
        assert_eq!(claude.models.get(Tier::Balanced), None);
        assert!(h.fallback && h.allow_project_tasks);
        assert!(toml::from_str::<Wrap>("[harness.routes]\nplaning = \"fast\"").is_err());
        assert!(toml::from_str::<Wrap>("[harness.routes]\ncoding = \"huge\"").is_err());
    }

    #[test]
    fn checks_and_claude_codes_sandbox() {
        let parse = |body: &str| toml::from_str::<Wrap>(&format!("[harness]\n{body}\n"));
        let h = parse("").expect("parses").harness;
        assert_eq!(h, HarnessConfig::default());
        assert!(h.checks);
        assert_eq!((h.check_rounds, h.check_minutes), (3, 15));
        assert_eq!(h.ask_minutes, 15);
        assert_eq!(h.claude_sandbox, SandboxMode::Auto);
        assert!(h.claude_hosts.is_empty() && h.claude_writable.is_empty());
        assert_eq!(h.claude_box, SandboxMode::Auto);
        assert_eq!(h.claude_network, ClaudeNetwork::Listed);
        assert!(h.claude_env.is_empty());

        let h = parse(
            r#"checks = false
check-rounds = 1
check-minutes = 5
claude-sandbox = "required"
claude-hosts = ["registry.example.com", "*.example.org", "127.0.0.1:5173"]
claude-network = "record"
claude-writable = ["~/.cache/fixture"]
claude-box = "off"
claude-env = ["GITHUB_TOKEN", "_x1"]"#,
        )
        .expect("parses")
        .harness;
        assert_eq!(h.claude_box, SandboxMode::Off);
        assert_eq!(h.claude_network, ClaudeNetwork::Record);
        assert_eq!(h.claude_env, ["GITHUB_TOKEN", "_x1"]);
        assert!(!h.checks);
        assert_eq!((h.check_rounds, h.check_minutes), (1, 5));
        assert_eq!(h.claude_sandbox, SandboxMode::Required);
        assert_eq!(h.claude_hosts.len(), 3);
        assert_eq!(h.claude_writable, [PathBuf::from("~/.cache/fixture")]);

        let refused = |body: &str| parse(body).err().map(|e| e.message().to_owned());
        for (body, why) in [
            ("check-rounds = 0", "checks = false"),
            ("check-minutes = 0", "at least 1"),
            ("ask-minutes = 1441", "a day"),
            ("claude-sandbox = \"on\"", "unknown variant"),
            (
                "claude-hosts = [\"https://example.com\"]",
                "without `https://`",
            ),
            ("claude-hosts = [\"*\"]", "not a host"),
            ("claude-hosts = [\"example.com/x\"]", "not a host"),
            ("claude-hosts = [\"\"]", "not a host"),
            // The system reads it as 127.0.0.1.
            ("claude-hosts = [\"127.1\"]", "not a host"),
            ("claude-network = \"off\"", "unknown variant"),
            ("claude-writable = [\"target\"]", "not a whole path"),
            ("claude-box = \"on\"", "unknown variant"),
            ("claude-env = [\"A\", \"1X\"]", "entry 2 is not the name"),
            ("claude-env = [\"\"]", "not the name"),
        ] {
            let said = refused(body).unwrap_or_else(|| panic!("{body} was taken"));
            assert!(said.contains(why), "{body}: {said}");
        }
        // Who wrote the value does not find it in the message.
        let said = refused("claude-env = [\"GITHUB_TOKEN=fixture-value\"]").expect("refused");
        assert!(!said.contains("fixture-value"), "{said}");
    }

    #[test]
    fn kinds_have_names_and_tiers() {
        for k in TaskKind::ALL {
            assert_eq!(TaskKind::from_name(k.name()), Some(k));
        }
        assert_eq!(
            TaskKind::from_name("small_edits"),
            Some(TaskKind::SmallEdits)
        );
        assert!(TaskKind::Coding.writes() && !TaskKind::Review.writes());
    }
}
