// SPDX-License-Identifier: GPL-3.0-or-later
//! `[agents]` and `[secrets]`: providers, agent profiles, MCP servers and
//! external CLI agents (M6, ARCHITECTURE.md §11, D-059).
//!
//! Only the shape lives here; `termos-ai` gives it meaning. Secrets are
//! never written in the config: a provider names one as
//! `keyring:<name>` (D-017), stored with `termos secret set <name>`.

use std::collections::BTreeMap;
use std::fmt;
use std::num::{NonZeroU16, NonZeroU32};
use std::path::PathBuf;

use serde::{Deserialize, Deserializer};

/// `[agents]`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct AgentsConfig {
    /// The profile `agent.open` uses when it names none.
    pub default_profile: String,
    /// Keep conversations on disk, so they can be resumed.
    pub history: bool,
    /// LLM providers by name (`[agents.providers.<name>]`).
    pub providers: BTreeMap<String, ProviderConfig>,
    /// Agent profiles by name: provider, model and permissions.
    pub profiles: BTreeMap<String, ProfileConfig>,
    /// MCP servers by name; a profile lists the ones it may use.
    pub mcp: BTreeMap<String, McpServerConfig>,
    /// External CLI agents (Claude Code, Codex CLI, …) by name, added to
    /// or replacing the built-in presets.
    #[serde(deserialize_with = "de_external")]
    pub external: BTreeMap<String, ExternalAgentConfig>,
    /// TermOS's own MCP server, for Claude Code and Codex CLI (D-094).
    pub termos_mcp: TermosMcpConfig,
    /// TermOS's skills for the coding CLIs (D-098).
    pub skills: SkillsConfig,
    /// The coding CLIs' hooks that tell TermOS an agent needs you (D-116).
    pub hooks: HooksConfig,
    /// Claude Code asks before each call of TermOS's MCP server that can
    /// start a program, also where "don't ask again" was said and in its auto
    /// mode. (Codex always asks before `run_in_pane`.)
    pub ask_each_run: bool,
    /// Hold the permission requests of Claude Code and Codex, so that they can
    /// be answered in the command center. Only a person's key or click there
    /// answers one. Off, they are only shown.
    pub answer_from_center: bool,
    /// Let Codex's window use its shared background server (`codex
    /// agents`). Its hooks and MCP servers then report as the pane that
    /// started the server (D-132).
    pub codex_daemon: bool,
    /// Give Claude Code windows the language servers TermOS installed
    /// (D-134). Off: they can need gigabytes, one set for each window.
    pub claude_lsp: bool,
    /// Keep the project's files as they were before and after each turn of
    /// an agent, so that a turn can be taken back (D-141). In the
    /// repository's own `.git` folder. Off, nothing new is kept.
    pub undo: bool,
    /// Days a turn can be taken back; then it goes, whatever `undo` says.
    pub undo_days: u16,
    /// What TermOS's own agent does when a conversation is full although the
    /// old results of tools are left out (D-158).
    pub summaries: Summaries,
}

/// `[agents] summaries`: whether the model's own notes may stand in for its
/// older turns, so that a long conversation goes on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Summaries {
    /// By itself, when it is needed.
    #[default]
    Auto,
    /// The window asks each time. Where nobody can answer it is as `Off`.
    Ask,
    /// Never: then the conversation ends there.
    Off,
}

/// `[agents.hooks]`: TermOS's hooks in Claude Code, Codex and Gemini CLI,
/// which mark an agent that needs you or finished (D-115, D-116).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct HooksConfig {
    /// Add them to each account's settings (with the CLIs, new accounts
    /// and agent windows).
    pub register: bool,
}

impl Default for HooksConfig {
    fn default() -> Self {
        Self { register: true }
    }
}

/// `[agents.skills]`: the skills that teach Claude Code, Codex and the
/// other coding CLIs to use TermOS (D-098).
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct SkillsConfig {
    /// Install and update them by themselves (with the CLIs, new accounts
    /// and when the server starts).
    pub install: bool,
}

impl Default for SkillsConfig {
    fn default() -> Self {
        Self { install: true }
    }
}

impl Default for AgentsConfig {
    fn default() -> Self {
        Self {
            default_profile: "default".into(),
            history: true,
            providers: BTreeMap::new(),
            profiles: BTreeMap::new(),
            mcp: BTreeMap::new(),
            external: BTreeMap::new(),
            termos_mcp: TermosMcpConfig::default(),
            skills: SkillsConfig::default(),
            hooks: HooksConfig::default(),
            ask_each_run: false,
            answer_from_center: true,
            codex_daemon: false,
            claude_lsp: false,
            undo: true,
            undo_days: 7,
            summaries: Summaries::Auto,
        }
    }
}

/// The tools of TermOS's MCP server (`termos mcp serve`).
pub const TERMOS_MCP_TOOLS: &[&str] = &[
    "list_panes",
    "read_pane",
    "read_output",
    "send_to_pane",
    "open_pane",
    "run_in_pane",
    "wait_for_pane",
    "delegate_task",
    "wait_for_task",
    "open_file",
    "run_command",
    "notify",
    "copy_to_clipboard",
];

/// `[agents.termos-mcp]`: TermOS's MCP server, which `termos agent
/// install` registers with Claude Code and Codex CLI (D-094). Whether you
/// are asked before a call is up to them and what you allowed there; these
/// rules are TermOS's own, on top.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct TermosMcpConfig {
    /// `termos agent install` registers the server with the agent.
    pub register: bool,
    /// Tools agents may not use (names from [`TERMOS_MCP_TOOLS`]).
    #[serde(deserialize_with = "termos_mcp_tools")]
    pub deny: Vec<String>,
    /// TermOS commands `run_command` refuses; `name.*` covers a group.
    pub deny_commands: Vec<String>,
}

/// What agents may not run through TermOS's MCP server unless the config says
/// otherwise: ending things, the computer's power and clock, locking, what
/// makes the user's keys go elsewhere, recording, and commands kept in files,
/// which would run outside an agent's sandbox (D-135).
pub const DENIED_COMMANDS: &[&str] = &[
    "session.quit",
    "client.detach",
    "workspace.kill",
    "pane.kill",
    "system.*",
    "session.lock",
    "clock.zone",
    "workspace.sync",
    "pane.sync",
    "pane.record",
    // With `copy_to_clipboard` it would type into the focused pane, which can
    // be the agent's own or one that asks something.
    "paste",
    "layout.open",
    "snippet.run",
    // A commit in the user's checkout, and their comments, are theirs to
    // send (D-139).
    "review.commit",
    "review.send",
    // Which pull request is followed says whose words are read there, and
    // when the user is called (D-157).
    "review.follow",
    // `termos worktree VERB`: commits, merges and pushes, and `discard X --yes`
    // asks nothing. `worktree.open` stays.
    "worktree.at",
    "worktree.run",
    // Which service sees the user's account is theirs to say (D-161).
    "mcp.login",
];

impl Default for TermosMcpConfig {
    fn default() -> Self {
        Self {
            register: true,
            deny: Vec::new(),
            deny_commands: DENIED_COMMANDS.iter().map(|c| (*c).to_owned()).collect(),
        }
    }
}

impl TermosMcpConfig {
    /// The entry of `deny` that forbids `tool`, if there is one. Who may not
    /// open a pane, or not type a command into one, may not run one in a new
    /// pane either; who may not read a pane is not told its last lines.
    pub fn denied_by(&self, tool: &str) -> Option<&str> {
        let implied: &[&str] = match tool {
            "run_in_pane" => &["open_pane", "send_to_pane"],
            "wait_for_pane" => &["read_pane"],
            _ => &[],
        };
        let denied = self.deny.iter().map(String::as_str);
        let mut denied = denied.filter(|d| *d == tool || implied.contains(d));
        denied.next()
    }

    /// Whether `run_command` may run `command` (its name, before any
    /// argument).
    pub fn command_allowed(&self, command: &str) -> bool {
        let name = command.split_whitespace().next().unwrap_or("");
        !self
            .deny_commands
            .iter()
            .any(|d| match d.strip_suffix('*') {
                Some(prefix) => name.starts_with(prefix),
                None => name == d,
            })
    }
}

fn termos_mcp_tools<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    let names = Vec::<String>::deserialize(d)?;
    for n in &names {
        if !TERMOS_MCP_TOOLS.contains(&n.as_str()) {
            return Err(serde::de::Error::custom(format!(
                "no tool `{n}` (there are {})",
                TERMOS_MCP_TOOLS.join(", ")
            )));
        }
    }
    Ok(names)
}

/// Which API a provider speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderKind {
    /// Anthropic's Messages API.
    Anthropic,
    /// OpenAI: its Responses API at its own address, else Chat Completions
    /// ([`ProviderConfig::api`]).
    Openai,
    /// Moonshot's Kimi (OpenAI-compatible, its own address).
    Kimi,
    /// Any OpenAI-compatible server: Ollama, vLLM, LM Studio, OpenRouter…
    OpenaiCompatible,
    /// TermOS's own model router (`termos models serve`, M7).
    Local,
}

impl ProviderKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::Openai => "openai",
            Self::Kimi => "kimi",
            Self::OpenaiCompatible => "openai-compatible",
            Self::Local => "local",
        }
    }
}

impl fmt::Display for ProviderKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// The two APIs of OpenAI, which other servers speak too.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OpenaiApi {
    /// Chat Completions.
    Chat,
    /// The Responses API.
    Responses,
}

/// `[agents.providers.<name>]`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct ProviderConfig {
    pub kind: ProviderKind,
    /// The API's address; each kind but `openai-compatible` has a default.
    pub base_url: Option<String>,
    /// Which of OpenAI's APIs to use. By itself: Responses for `openai` at
    /// OpenAI's own address, Chat Completions everywhere else.
    pub api: Option<OpenaiApi>,
    /// The API key, as `keyring:<name>`.
    pub key: Option<SecretRef>,
    /// Most tokens one reply may have (default: what the provider lists
    /// for the model, else 32000).
    pub max_tokens: Option<u32>,
    /// How many tokens its models take, conversation and reply together,
    /// for a server that does not say.
    pub context: Option<NonZeroU32>,
    /// Prices in US dollars per million tokens, by model id. Costs are
    /// shown only for models priced here or by the provider's own list.
    #[serde(default)]
    pub prices: BTreeMap<String, Price>,
}

impl ProviderConfig {
    /// One of `kind` with nothing else said.
    pub fn new(kind: ProviderKind) -> Self {
        Self {
            kind,
            base_url: None,
            api: None,
            key: None,
            max_tokens: None,
            context: None,
            prices: BTreeMap::new(),
        }
    }
}

/// Prices in US dollars per million tokens.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct Price {
    pub input: f64,
    pub output: f64,
    /// Input read from the provider's prompt cache (default: `input`).
    pub cache_read: Option<f64>,
    /// Input written to the prompt cache (default: `input`).
    pub cache_write: Option<f64>,
}

/// A secret named in the config: `keyring:<name>` (D-017).
#[derive(Clone, PartialEq, Eq)]
pub struct SecretRef(String);

impl SecretRef {
    /// Parses `keyring:<name>`.
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.strip_prefix("keyring:") {
            Some(name) if valid_secret_name(name) => Ok(Self(name.to_owned())),
            Some(_) => Err(format!(
                "invalid secret name in `{s}`: use letters, digits, `.`, `-` and `_`"
            )),
            None => Err(format!(
                "secrets are named, never written here: use `keyring:<name>` and store the value \
                 with `termos secret set <name>` (got `{}`)",
                shown_ref(s)
            )),
        }
    }

    /// The secret's name.
    pub fn name(&self) -> &str {
        &self.0
    }
}

/// What a wrong `key` value shows in an error: a value that is not a
/// reference may be the key itself, so only its start is repeated.
fn shown_ref(s: &str) -> String {
    let start: String = s.chars().take(8).collect();
    if s.chars().count() > 8 {
        format!("{start}…")
    } else {
        start
    }
}

/// Secret names: what `termos secret set` accepts.
pub fn valid_secret_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

impl fmt::Debug for SecretRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "keyring:{}", self.0)
    }
}

impl fmt::Display for SecretRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "keyring:{}", self.0)
    }
}

impl<'de> Deserialize<'de> for SecretRef {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Self::parse(&s).map_err(serde::de::Error::custom)
    }
}

/// What a profile does with one class of tool call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Rule {
    /// Ask in the agent window each time (or once per session).
    #[default]
    Ask,
    /// Run it without asking (destructive and network actions still ask).
    Allow,
    /// Refuse it; the model is told.
    Deny,
}

impl fmt::Display for Rule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Ask => "ask",
            Self::Allow => "allow",
            Self::Deny => "deny",
        })
    }
}

/// `[agents.profiles.<name>.tools]`: a rule per class of tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct ToolRules {
    /// `read_file`, `list_dir`, `search_code` inside the readable paths.
    pub read: Rule,
    /// `write_file`, `edit_file` inside the writable paths.
    pub write: Rule,
    /// `run_command`.
    pub command: Rule,
    /// `fetch_url`, and commands that ask for the network.
    pub network: Rule,
    /// Tools of MCP servers.
    pub mcp: Rule,
}

impl Default for ToolRules {
    fn default() -> Self {
        Self {
            read: Rule::Allow,
            write: Rule::Ask,
            command: Rule::Ask,
            network: Rule::Ask,
            mcp: Rule::Ask,
        }
    }
}

/// Where commands run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SandboxMode {
    /// The system's sandbox where it works (bubblewrap and Landlock, Seatbelt,
    /// an AppContainer); with less, say so and ask
    /// before every command.
    #[default]
    Auto,
    /// Refuse to run commands without a whole one.
    Required,
    /// Run commands without a sandbox (they still follow the rules).
    Off,
}

impl fmt::Display for SandboxMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Auto => "auto",
            Self::Required => "required",
            Self::Off => "off",
        })
    }
}

/// `[agents.profiles.<name>]`.
#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct ProfileConfig {
    /// The provider (default: the only one configured, else ask).
    pub provider: Option<String>,
    /// The model id (default: pick from the provider's list).
    pub model: Option<String>,
    /// Extra instructions for the model, after TermOS's own.
    pub instructions: Option<String>,
    pub tools: ToolRules,
    /// Readable outside the workspace (the folder the agent works in).
    pub read_paths: Vec<PathBuf>,
    /// Writable besides the workspace.
    pub write_paths: Vec<PathBuf>,
    /// Commands that run without asking (patterns, `*` matches anything),
    /// unless they are destructive or need the network.
    pub allow_commands: Vec<String>,
    /// Commands that are always refused (patterns).
    pub deny_commands: Vec<String>,
    /// Domains `fetch_url` may reach (`*.example.com` covers subdomains);
    /// empty: any, after asking.
    pub domains: Vec<String>,
    /// MCP servers (names under `[agents.mcp]`) this profile may use.
    pub mcp_servers: Vec<String>,
    pub sandbox: SandboxMode,
}

/// `[agents.mcp.<name>]`: a server started with `command` (stdio) or
/// reached at `url` (streamable HTTP).
///
/// One with a `url` and no `key` may want the user to sign in in a browser
/// (`termos mcp login`, D-161).
#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct McpServerConfig {
    pub command: Vec<String>,
    pub url: Option<String>,
    /// A token for `url`, as `keyring:<name>`.
    pub key: Option<SecretRef>,
    /// The word before `key` in its header, where that is not `Bearer`.
    pub key_scheme: Option<String>,
    /// For a sign-in at a service where programs are registered by hand: the
    /// app's id and secret there.
    pub client_id: Option<String>,
    pub client_secret: Option<SecretRef>,
    /// The port on this computer to which the browser comes back, where the
    /// service wants to know it before (default: any free one).
    pub callback_port: Option<NonZeroU16>,
    /// The rights to ask for (default: those the server names).
    pub scopes: Vec<String>,
    /// Extra environment for `command`.
    pub env: BTreeMap<String, EnvValue>,
    /// A local server's sandbox may reach the network.
    pub network: bool,
    /// Folders a local server may write besides the workspace.
    pub write_paths: Vec<PathBuf>,
}

impl McpServerConfig {
    /// Every secret it names.
    pub fn secrets(&self) -> impl Iterator<Item = &SecretRef> {
        let of_env = self.env.values().filter_map(|v| match v {
            EnvValue::Secret(r) => Some(r),
            EnvValue::Plain(_) => None,
        });
        self.key.iter().chain(&self.client_secret).chain(of_env)
    }
}

/// A variable for a local MCP server: as it is, or a secret's name.
#[derive(Clone, PartialEq, Eq)]
pub enum EnvValue {
    Plain(String),
    Secret(SecretRef),
}

impl fmt::Debug for EnvValue {
    // Many have a token in it: `keyring:` came later.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Plain(_) => f.write_str("(a value)"),
            Self::Secret(r) => r.fmt(f),
        }
    }
}

impl<'de> Deserialize<'de> for EnvValue {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        if s.starts_with("keyring:") {
            let named = SecretRef::parse(&s).map_err(serde::de::Error::custom)?;
            return Ok(Self::Secret(named));
        }
        Ok(Self::Plain(s))
    }
}

/// Where an agent CLI in the sandbox can go: `true`, `false`, `"ask"` or
/// `"record"` (D-171).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AgentNetwork {
    /// Everywhere, also to the servers of this computer.
    #[default]
    Open,
    /// Nowhere.
    Off,
    /// Where it needs to, and where the user lets it when they are asked.
    Ask,
    /// Everywhere on the internet, and TermOS writes down where that was.
    Record,
}

impl AgentNetwork {
    /// Whether TermOS stands between it and the network.
    pub fn is_watched(self) -> bool {
        matches!(self, Self::Ask | Self::Record)
    }
}

impl<'de> Deserialize<'de> for AgentNetwork {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl serde::de::Visitor<'_> for V {
            type Value = AgentNetwork;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("`true`, `false`, `\"ask\"` or `\"record\"`")
            }

            fn visit_bool<E>(self, on: bool) -> Result<AgentNetwork, E> {
                Ok(if on {
                    AgentNetwork::Open
                } else {
                    AgentNetwork::Off
                })
            }

            fn visit_str<E: serde::de::Error>(self, word: &str) -> Result<AgentNetwork, E> {
                match word {
                    "ask" => Ok(AgentNetwork::Ask),
                    "record" => Ok(AgentNetwork::Record),
                    _ => Err(E::invalid_value(serde::de::Unexpected::Str(word), &self)),
                }
            }
        }
        d.deserialize_any(V)
    }
}

/// Without the sandbox nothing would stand in the way: who asks for that is
/// told, not left to believe that something does.
fn de_external<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<BTreeMap<String, ExternalAgentConfig>, D::Error> {
    let all = BTreeMap::<String, ExternalAgentConfig>::deserialize(d)?;
    match all
        .iter()
        .find(|(_, c)| c.network.is_watched() && !c.sandbox)
    {
        Some((name, _)) => Err(serde::de::Error::custom(format!(
            "[agents.external.{name}] `network = \"ask\"` (or \"record\") needs `sandbox = true` beside it"
        ))),
        None => Ok(all),
    }
}

/// `[agents.external.<name>]`: a CLI agent opened in a terminal window.
#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct ExternalAgentConfig {
    /// The program and its arguments.
    pub command: Vec<String>,
    /// Shown in the palette.
    pub description: Option<String>,
    /// Run it in the sandbox: the workspace and `write-paths` writable.
    pub sandbox: bool,
    /// Where it can go in the sandbox (it needs to reach its API).
    pub network: AgentNetwork,
    /// What it reaches without a question, besides what it needs itself.
    #[serde(deserialize_with = "super::harness::de_hosts")]
    pub hosts: Vec<String>,
    /// Writable besides the workspace (its own settings, e.g. `~/.claude`).
    pub write_paths: Vec<PathBuf>,
}

/// Where API keys are kept (`[secrets]`, D-058).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SecretStoreKind {
    /// The OS keyring where it answers, else the secrets file; a key is
    /// looked for in both.
    #[default]
    Auto,
    /// The OS keyring (Secret Service, Keychain, Credential Manager).
    Keyring,
    /// An age file encrypted to a passphrase.
    File,
}

/// `[secrets]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct SecretsConfig {
    pub store: SecretStoreKind,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The guide prints the default for people who make a list of their own.
    /// What is missing there is open to every agent of theirs.
    #[test]
    fn the_guide_has_the_whole_list_of_denied_commands() {
        const GUIDE: &str = include_str!("../../../../docs/agents.md");
        let (_, list) = GUIDE
            .split_once("deny-commands = [      # the default")
            .expect("the list");
        let (list, _) = list.split_once(']').expect("its end");
        let lines = list.lines().map(|l| l.split('#').next().unwrap_or(""));
        let names: Vec<String> = lines
            .flat_map(|l| l.split(','))
            .map(|n| n.trim().trim_matches('"').to_owned())
            .filter(|n| !n.is_empty())
            .collect();
        assert_eq!(names, DENIED_COMMANDS);
    }

    #[test]
    fn a_window_that_asks_needs_the_sandbox() {
        let read = |text: &str| {
            let text = format!("[agents.external.claude]\n{text}\n");
            let c = crate::config::Config::parse(&text, std::path::Path::new("c.toml"));
            c.map(|c| c.agents.external["claude"].clone())
                .map_err(|e| e.to_string())
        };
        for (text, is) in [
            ("", AgentNetwork::Open),
            ("network = true", AgentNetwork::Open),
            ("sandbox = true\nnetwork = false", AgentNetwork::Off),
            ("sandbox = true\nnetwork = \"ask\"", AgentNetwork::Ask),
            ("network = \"record\"\nsandbox = true", AgentNetwork::Record),
        ] {
            assert_eq!(read(text).expect(text).network, is, "{text}");
        }
        for (text, why) in [
            (
                "network = \"ask\"",
                "[agents.external.claude] `network = \"ask\"`",
            ),
            (
                "sandbox = true\nnetwork = \"yes\"",
                "`true`, `false`, `\"ask\"` or `\"record\"`",
            ),
            ("hosts = [\"https://crates.io\"]", "not a host's name"),
        ] {
            let e = read(text).expect_err(text);
            assert!(e.contains(why), "{e}");
        }
    }

    #[test]
    fn secret_refs_are_names_only() {
        assert_eq!(
            SecretRef::parse("keyring:anthropic").map(|r| r.name().to_owned()),
            Ok("anthropic".into())
        );
        let err = SecretRef::parse("sk-ant-abcdefghijklmnop").expect_err("a value");
        assert!(err.contains("keyring:<name>"), "{err}");
        // A key pasted by mistake is not repeated in full.
        assert!(!err.contains("abcdefghijklmnop"), "{err}");
        assert!(SecretRef::parse("keyring:").is_err());
        assert!(SecretRef::parse("keyring:a/b").is_err());
    }

    #[test]
    fn a_servers_secrets_are_named_and_its_variables_not_shown() {
        let c: McpServerConfig = toml::from_str(
            "command = [\"srv\"]\nclient-secret = \"keyring:app\"\ncallback-port = 3118\n\
             scopes = [\"read\"]\n\
             env = { TOKEN = \"keyring:tok\", OLD = \"plain-canary\", URL = \"http://x\" }\n",
        )
        .expect("parses");
        assert_eq!(c.env["OLD"], EnvValue::Plain("plain-canary".into()));
        let named: Vec<&str> = c.secrets().map(SecretRef::name).collect();
        assert_eq!(named, ["app", "tok"]);
        let shown = format!("{c:?}");
        assert!(shown.contains("keyring:tok"), "{shown}");
        assert!(!shown.contains("plain-canary"), "{shown}");
        for bad in [
            "env = { TOKEN = \"keyring:a/b\" }",
            "client-secret = \"abcdefghijkl\"",
            "callback-port = 0",
        ] {
            assert!(toml::from_str::<McpServerConfig>(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_provider_can_say_how_much_its_models_take() {
        let parse = |line: &str| {
            toml::from_str::<ProviderConfig>(&format!("kind = \"openai-compatible\"\n{line}\n"))
        };
        let c = parse("context = 32768").expect("parses");
        assert_eq!(c.context.map(NonZeroU32::get), Some(32768));
        assert_eq!(
            parse("").expect("parses"),
            ProviderConfig::new(ProviderKind::OpenaiCompatible)
        );
        for bad in ["context = 0", "context = -1", "context = \"32K\""] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_provider_can_say_which_of_openais_apis_it_has() {
        let parse =
            |line: &str| toml::from_str::<ProviderConfig>(&format!("kind = \"openai\"\n{line}\n"));
        assert_eq!(parse("").expect("parses").api, None);
        let api = |line: &str| parse(line).expect("parses").api;
        assert_eq!(api("api = \"chat\""), Some(OpenaiApi::Chat));
        assert_eq!(api("api = \"responses\""), Some(OpenaiApi::Responses));
        let e = parse("api = \"completions\"").expect_err("no such API");
        let e = e.to_string();
        assert!(e.contains("`completions`"), "{e}");
        assert!(e.contains("`chat`") && e.contains("`responses`"), "{e}");
    }

    #[test]
    fn long_conversations_are_summarised_unless_it_says_otherwise() {
        let parse = |line: &str| toml::from_str::<AgentsConfig>(line).map(|c| c.summaries);
        assert_eq!(parse("").expect("parses"), Summaries::Auto);
        for (word, is) in [
            ("auto", Summaries::Auto),
            ("ask", Summaries::Ask),
            ("off", Summaries::Off),
        ] {
            let line = format!("summaries = \"{word}\"");
            assert_eq!(parse(&line).expect("parses"), is);
        }
        assert!(parse("summaries = \"never\"").is_err());
        assert!(parse("summaries = true").is_err());
    }

    #[test]
    fn termos_mcp_rules() {
        let c: AgentsConfig = toml::from_str(
            "[termos-mcp]\ndeny = [\"read_pane\"]\ndeny-commands = [\"session.*\", \"pane.kill\"]\n",
        )
        .expect("parses");
        assert_eq!(c.termos_mcp.deny, ["read_pane"]);
        assert_eq!(c.termos_mcp.denied_by("read_pane"), Some("read_pane"));
        assert_eq!(c.termos_mcp.denied_by("run_in_pane"), None);
        // The new tools are no way around a rule that was there before them.
        assert_eq!(c.termos_mcp.denied_by("wait_for_pane"), Some("read_pane"));
        for old in ["open_pane", "send_to_pane"] {
            let rules = TermosMcpConfig {
                deny: vec![old.into()],
                ..TermosMcpConfig::default()
            };
            assert_eq!(rules.denied_by("run_in_pane"), Some(old));
            assert_eq!(rules.denied_by("wait_for_pane"), None);
        }
        assert!(c.termos_mcp.register);
        assert!(!c.termos_mcp.command_allowed("session.new"));
        assert!(!c.termos_mcp.command_allowed("pane.kill"));
        assert!(c.termos_mcp.command_allowed("pane.split-right"));
        assert!(c.termos_mcp.command_allowed("layout.select tiled"));
        let d = TermosMcpConfig::default();
        assert!(!d.command_allowed("session.quit"));
        assert!(d.command_allowed("monitor.open"));
        // Not even what the agent put on the clipboard.
        assert!(!d.command_allowed("paste"));
        let err = toml::from_str::<AgentsConfig>("[termos-mcp]\ndeny = [\"rm_rf\"]\n")
            .expect_err("unknown tool");
        assert!(err.to_string().contains("no tool `rm_rf`"), "{err}");
    }

    /// What an agent could push, merge or throw away with, and whose words it
    /// would have read to it, are the user's to start (D-157).
    #[test]
    fn agents_cannot_follow_merge_push_or_sign_in_by_a_command() {
        let d = TermosMcpConfig::default();
        for command in [
            "review.follow",
            "review.follow /p",
            "worktree.at pr /p",
            "worktree.at merge /p",
            "worktree.at commit /p",
            "worktree.run pr fix --yes",
            "worktree.run discard fix --yes",
            "mcp.login",
            "mcp.login tracker",
        ] {
            assert!(!d.command_allowed(command), "{command}");
        }
        for command in ["worktree.open fix", "review.open", "review.check"] {
            assert!(d.command_allowed(command), "{command}");
        }
    }
}
