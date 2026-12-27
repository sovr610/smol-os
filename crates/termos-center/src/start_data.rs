// SPDX-License-Identifier: GPL-3.0-or-later
//! What the start page ([`crate::start`]) offers and writes down (D-153):
//! the services a key can be of, the provider a key becomes in
//! `config.toml`, what a machine is good for, and which models of the Hub
//! are shown first. What it asks of the computer and the network is
//! [`Setup`]; the `termos` program answers that.

use std::path::Path;
use std::sync::Arc;

use secrecy::SecretString;
use termos_ai::provider::default_base_url;
use termos_core::config::Config;
use termos_core::config::agents::{
    McpServerConfig, ProviderConfig, ProviderKind, valid_secret_name,
};
use termos_core::config::models::AGENT_CONTEXT;
use termos_core::config_edit::{edit, set, table};
use termos_models::catalog::Plan;
use termos_models::fit::Placement;

/// The provider that a downloaded model is without any settings (D-148).
pub const LOCAL: &str = "local";

/// The work behind the page. Every call may take long: they run on threads of
/// their own.
pub trait Setup: Send + Sync {
    /// The agent CLIs, and how each stands.
    fn clis(&self) -> Vec<Cli>;
    /// The providers TermOS's agent has already, and whether they work.
    fn providers(&self) -> Vec<Configured>;
    /// Asks the service whether it takes the key.
    fn check(&self, target: &Target, key: Option<&SecretString>) -> Result<Checked, String>;
    /// What storing a key needs from the user first.
    fn store_needs(&self) -> Needs;
    /// Unlocks the secrets file, or makes it.
    fn open_store(&self, needs: Needs, passphrase: SecretString) -> Result<(), String>;
    /// Stores the key and writes the provider into the config.
    fn save(&self, checked: &Checked, key: Option<SecretString>) -> Result<Saved, String>;
    /// This computer, and the models it has.
    fn machine(&self) -> Machine;
    /// The provider's name for a model of this computer.
    fn local_provider(&self) -> Result<String, String>;
    /// Models of the Hub, best first. `looked_at` hears how far it is (done,
    /// of how many), and says whether anybody still waits.
    fn search(
        &self,
        query: &str,
        looked_at: &(dyn Fn(usize, usize) -> bool + Sync),
    ) -> Result<Vec<Offer>, String>;
    /// The room a download takes and there is.
    fn room(&self, plan: &Plan) -> Room;
    /// Starts it ([`crate::downloads::Downloads`] knows how it goes).
    fn download(&self, plan: &Arc<Plan>) -> Result<(), String>;
    /// What the router calls a model that was downloaded.
    fn id_of(&self, plan: &Plan) -> Option<String>;
}

/// An agent CLI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cli {
    /// `claude`, as the desktop's commands call it.
    pub name: &'static str,
    /// "Claude Code".
    pub title: &'static str,
    /// The account in use.
    pub account: String,
    pub state: CliState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliState {
    /// Its makers have none for this system.
    Unsupported,
    Missing,
    SignedOut,
    /// As whom, in the CLI's words.
    SignedIn(String),
    /// Installed; it did not say whether somebody is signed in.
    Unknown,
}

/// A service with an API that takes a key.
#[derive(Debug, PartialEq, Eq)]
pub struct Service {
    /// The provider's name in the config.
    pub name: &'static str,
    pub title: &'static str,
    pub kind: ProviderKind,
    /// Its address, where the kind has none of its own.
    pub base_url: Option<&'static str>,
    /// Where one gets a key.
    pub keys_at: &'static str,
    /// Only a good key opens this address, for a service that lists its
    /// models for everybody.
    pub opened_by_key: Option<&'static str>,
}

pub const SERVICES: [Service; 4] = [
    Service {
        name: "anthropic",
        title: "Anthropic",
        kind: ProviderKind::Anthropic,
        base_url: None,
        keys_at: "https://platform.claude.com/settings/keys",
        opened_by_key: None,
    },
    Service {
        name: "openai",
        title: "OpenAI",
        kind: ProviderKind::Openai,
        base_url: None,
        keys_at: "https://platform.openai.com/api-keys",
        opened_by_key: None,
    },
    Service {
        name: "moonshot",
        title: "Moonshot (Kimi)",
        kind: ProviderKind::Kimi,
        base_url: None,
        keys_at: "https://platform.kimi.ai/console/api-keys",
        opened_by_key: None,
    },
    Service {
        name: "openrouter",
        title: "OpenRouter",
        kind: ProviderKind::OpenaiCompatible,
        base_url: Some("https://openrouter.ai/api/v1"),
        keys_at: "https://openrouter.ai/keys",
        opened_by_key: Some("https://openrouter.ai/api/v1/key"),
    },
];

/// A provider of TermOS's agent, as the config has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Configured {
    /// Its name in the config.
    pub name: String,
    pub address: String,
    pub state: Standing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standing {
    Ready,
    /// It wants a key, and there is none.
    NoKey,
    /// TermOS's model router, and no model for it.
    NoModel,
    /// New conversations are to use it, and there is none of that name.
    Gone,
}

impl Configured {
    pub fn new(name: &str, p: &ProviderConfig, state: Standing) -> Self {
        Self {
            name: name.to_owned(),
            address: address_of(p.kind, p.base_url.as_deref()).unwrap_or_default(),
            state,
        }
    }

    pub fn is_ready(&self) -> bool {
        self.state == Standing::Ready
    }

    /// The service it is, at that service's own address: a company's proxy
    /// is something else, with keys of its own.
    pub fn is(&self, s: &Service) -> bool {
        address_of(s.kind, s.base_url).is_some_and(|a| a == self.address)
    }
}

/// The provider that a new key for `service` goes to, as [`known`] finds it.
pub fn of_service<'a>(all: &'a [Configured], service: &Service) -> Option<&'a Configured> {
    let its = || all.iter().filter(|p| p.is(service));
    its()
        .find(|p| p.name == service.name)
        .or_else(|| its().next())
}

/// Where a provider's requests go.
fn address_of(kind: ProviderKind, base_url: Option<&str>) -> Option<String> {
    let url = base_url.or(default_base_url(kind))?;
    Some(url.trim_end_matches('/').to_owned())
}

/// What a key is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Service(&'static Service),
    /// A server at an address, as the user typed it.
    Server(String),
    /// A provider of the config that lacks its key.
    Configured(Configured),
}

impl Target {
    pub fn title(&self) -> &str {
        match self {
            Self::Service(s) => s.title,
            Self::Server(address) => address,
            Self::Configured(own) => &own.name,
        }
    }

    /// The provider kind, and the addresses to try, the likeliest first.
    pub fn addresses(&self, config: &Config) -> (ProviderKind, Vec<Option<String>>) {
        match self {
            Self::Service(s) => (s.kind, vec![s.base_url.map(str::to_owned)]),
            Self::Server(typed) => (
                ProviderKind::OpenaiCompatible,
                addresses(typed).into_iter().map(Some).collect(),
            ),
            Self::Configured(own) => match config.agents.providers.get(&own.name) {
                Some(p) if Configured::new(&own.name, p, own.state) == *own => {
                    (p.kind, vec![p.base_url.clone()])
                }
                // Another one than the user was shown.
                _ => (ProviderKind::OpenaiCompatible, Vec::new()),
            },
        }
    }
}

/// A key (or a server without one) that works.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checked {
    pub target: Target,
    /// The address that answered, where the config has to name it.
    pub base_url: Option<String>,
    /// Its one model, when it has just one.
    pub only_model: Option<String>,
}

/// What the user has to type before a key can be stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Needs {
    Nothing,
    /// The secrets file is locked.
    Passphrase,
    /// There is no keyring and no file yet.
    NewPassphrase,
}

/// A provider that is written down.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Saved {
    /// Its name in the config.
    pub provider: String,
    pub model: Option<String>,
    /// What the user is told: where the key is, what a new conversation uses.
    pub said: String,
}

/// The addresses that `typed` can mean. Servers for AI models nearly always
/// answer below `/v1`, and nearly nobody knows.
pub fn addresses(typed: &str) -> Vec<String> {
    let typed = typed.trim();
    if typed.ends_with("://") || typed.contains(char::is_whitespace) {
        return Vec::new();
    }
    let typed = typed.trim_end_matches('/');
    let full = if let Some((scheme, _)) = typed.split_once("://") {
        if !matches!(scheme, "http" | "https") {
            return Vec::new();
        }
        typed.to_owned()
    } else {
        // In one's own network hardly any server has a certificate.
        let host = host_of(typed);
        let near = host == "localhost"
            || host.parse::<std::net::IpAddr>().is_ok()
            || !host.contains('.')
            || host.ends_with(".local");
        format!("{}://{typed}", if near { "http" } else { "https" })
    };
    let rest = full.split_once("://").map_or("", |(_, r)| r);
    if host_of(rest).is_empty() {
        Vec::new()
    } else if rest.contains('/') {
        vec![full]
    } else {
        vec![format!("{full}/v1"), full]
    }
}

/// The host in `box:8080/v1` or `http://[::1]:8080`.
fn host_of(address: &str) -> &str {
    let rest = address.split_once("://").map_or(address, |(_, r)| r);
    let host = rest.split('/').next().unwrap_or(rest);
    let host = host.rsplit_once('@').map_or(host, |(_, h)| h);
    match host.strip_prefix('[') {
        Some(six) => six.split(']').next().unwrap_or(six),
        None => host.split(':').next().unwrap_or(host),
    }
}

/// Whether what is sent to `address` can be read on its way: no encryption,
/// and not this computer.
pub fn is_open(address: &str) -> bool {
    let host = host_of(address);
    let here = host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    address.starts_with("http://") && !here
}

/// Where the provider for `target` is, or goes, in the config.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    name: String,
    /// The name its key is stored under.
    key: String,
    /// The config has it already.
    there: bool,
}

/// The provider that `config` has at an address already. Never one at another
/// address: a key goes where the user was told, and nowhere else.
fn known<'a>(
    config: &'a Config,
    kind: ProviderKind,
    base_url: Option<&str>,
    name: &str,
) -> Option<(&'a String, &'a ProviderConfig)> {
    let providers = &config.agents.providers;
    let same = |p: &ProviderConfig| {
        // All other kinds speak OpenAI's API.
        (p.kind == ProviderKind::Anthropic) == (kind == ProviderKind::Anthropic)
            && address_of(p.kind, p.base_url.as_deref()) == address_of(kind, base_url)
    };
    providers
        .get_key_value(name)
        .filter(|(_, p)| same(p))
        .or_else(|| providers.iter().find(|(_, p)| same(p)))
}

/// `config`'s entry for a service: the one it has, else a new one whose name
/// and whose key's name mean nothing else yet.
fn entry(config: &Config, kind: ProviderKind, base_url: Option<&str>, name: &str) -> Entry {
    let agents = &config.agents;
    if let Some((name, p)) = known(config, kind, base_url, name) {
        return there(config, name, p);
    }
    let free = |n: &str| !agents.providers.contains_key(n) && !names_a_key(config, n);
    let name = numbered(name, free);
    Entry {
        key: name.clone(),
        name,
        there: false,
    }
}

/// The entry of a provider that `config` has.
fn there(config: &Config, name: &str, p: &ProviderConfig) -> Entry {
    let key = p.key.as_ref().map(|k| k.name().to_owned());
    Entry {
        key: key.unwrap_or_else(|| free_key(config, name)),
        name: name.to_owned(),
        there: true,
    }
}

/// `name`, or `name-2`, `name-3`…: the first that is free.
fn numbered(name: &str, free: impl Fn(&str) -> bool) -> String {
    let others = (2..).map(|n| format!("{name}-{n}"));
    std::iter::once(name.to_owned())
        .chain(others)
        .find(|n| free(n))
        .expect("one of endlessly many is free")
}

/// Whether the config names a key so, for whatever it is.
fn names_a_key(config: &Config, name: &str) -> bool {
    let agents = &config.agents;
    let of_providers = agents.providers.values().filter_map(|p| p.key.as_ref());
    let of_servers = agents.mcp.values().flat_map(McpServerConfig::secrets);
    of_providers
        .chain(of_servers)
        .chain(config.models.token.as_ref())
        .any(|k| k.name() == name)
}

/// A name for the key of the provider `name`, which may have been given a
/// name no key can have.
fn free_key(config: &Config, name: &str) -> String {
    let name = if valid_secret_name(name) {
        name
    } else {
        "provider"
    };
    numbered(name, |n| !names_a_key(config, n))
}

/// The name under which the key for `checked` is stored.
pub fn key_name(config: &Config, checked: &Checked) -> String {
    entry_of(config, checked).key
}

fn entry_of(config: &Config, checked: &Checked) -> Entry {
    match &checked.target {
        Target::Service(s) => entry(config, s.kind, s.base_url, s.name),
        Target::Server(_) => {
            let url = checked.base_url.as_deref();
            let host: String = host_of(url.unwrap_or_default())
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                .collect();
            let host = host.trim_matches('-').to_ascii_lowercase();
            let name = if host.is_empty() { "server" } else { &host };
            entry(config, ProviderKind::OpenaiCompatible, url, name)
        }
        Target::Configured(own) => match config.agents.providers.get(&own.name) {
            Some(p) => there(config, &own.name, p),
            // It was taken out of the config meanwhile.
            None => entry(
                config,
                ProviderKind::OpenaiCompatible,
                checked.base_url.as_deref(),
                &own.name,
            ),
        },
    }
}

/// Writes the provider for `checked` into the config at `file`; `keyed`: its
/// key is stored under [`key_name`]. Gives back its name, and what a new
/// conversation uses from now on.
///
/// The default profile names the provider when it named none and there was
/// one other at most: who has several is asked at each conversation, and
/// chose that.
pub fn write_provider(
    file: &Path,
    config: &Config,
    checked: &Checked,
    keyed: bool,
) -> Result<(String, String), String> {
    let e = entry_of(config, checked);
    let profile = &config.agents.default_profile;
    let default = config
        .agents
        .profiles
        .get(profile)
        .and_then(|p| p.provider.clone())
        // The name of nothing: each new conversation would end there.
        .filter(|n| n == LOCAL || config.agents.providers.contains_key(n));
    let others = config
        .agents
        .providers
        .keys()
        .filter(|n| **n != e.name)
        .count();
    let takes_over = default.is_none() && others <= 1;
    edit(file, |doc| {
        let agents = table(doc, "agents");
        let provider = table(table(agents, "providers"), &e.name);
        if !e.there {
            let kind = match &checked.target {
                Target::Service(s) => s.kind,
                Target::Server(_) | Target::Configured(_) => ProviderKind::OpenaiCompatible,
            };
            set(provider, "kind", kind.name());
            if let Some(url) = &checked.base_url {
                set(provider, "base-url", url);
            }
        }
        if keyed {
            set(provider, "key", format!("keyring:{}", e.key));
        }
        if takes_over {
            let profile = table(table(agents, "profiles"), profile);
            set(profile, "provider", &e.name);
        }
    })?;
    let next = match default {
        Some(d) if d != e.name => format!("New conversations still begin with {d}."),
        None if !takes_over => "A new conversation asks which provider to use.".to_owned(),
        _ => format!("New conversations use {}.", e.name),
    };
    Ok((e.name, next))
}

/// Writes a provider for TermOS's model router, for who has given the name
/// `local` to something else, and gives back its name.
pub fn write_router(file: &Path, config: &Config) -> Result<String, String> {
    let providers = &config.agents.providers;
    let name = numbered("this-computer", |n| !providers.contains_key(n));
    edit(file, |doc| {
        let provider = table(table(table(doc, "agents"), "providers"), &name);
        set(provider, "kind", ProviderKind::Local.name());
    })?;
    Ok(name)
}

/// This computer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Machine {
    /// Its memory and graphics cards, in one line.
    pub has: String,
    pub good_for: String,
    /// The models that answer a chat, those that fit first.
    pub models: Vec<Downloaded>,
    /// Codex CLI is here, and can use them as well (D-160).
    pub codex: bool,
}

/// A model that is here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Downloaded {
    /// What the router calls it.
    pub id: String,
    pub size: u64,
    pub fitness: Fitness,
}

/// How well a model runs here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fitness {
    pub placement: Placement,
    /// Tokens of context it would get.
    pub context: u64,
    /// It was made to use tools.
    pub tools: bool,
}

impl Fitness {
    pub fn fits(self) -> bool {
        self.placement != Placement::TooBig
    }

    /// For somebody who has never heard of layers and tokens.
    pub fn words(self) -> String {
        if !self.fits() {
            return "too large for this computer".into();
        }
        let good = if !self.tools {
            "can talk, but hardly work with files"
        } else if self.context < AGENT_CONTEXT {
            "for short talks only"
        } else {
            "good for agent work"
        };
        let speed = match self.placement {
            Placement::Gpu => "fast: all on the graphics card",
            Placement::Partial { .. } => "partly on the graphics card",
            Placement::Cpu | Placement::TooBig => "slow: no graphics card for it",
        };
        format!("{good} · {speed}")
    }

    /// The best first: what fits, with 32K of context and tools, where it
    /// runs fastest.
    fn rank(self) -> (bool, bool, bool, bool, u8) {
        let place = match self.placement {
            Placement::Gpu => 0,
            Placement::Partial { .. } => 1,
            Placement::Cpu | Placement::TooBig => 2,
        };
        (
            !self.fits(),
            !self.tools,
            self.context < AGENT_CONTEXT,
            self.context < GOOD_CONTEXT,
            place,
        )
    }
}

/// Enough context for longer work.
const GOOD_CONTEXT: u64 = 32_768;

/// A model of the Hub, and what is downloaded of it.
#[derive(Debug, Clone)]
pub struct Offer {
    pub plan: Arc<Plan>,
    pub size: u64,
    pub licence: Option<String>,
    /// Its owner gives the files only to who has asked.
    pub gated: bool,
    pub fitness: Fitness,
}

/// Puts the best first. Between equals the order stays: the Hub's, by
/// downloads.
pub fn rank_offers(offers: &mut [Offer]) {
    offers.sort_by_key(|o| o.fitness.rank());
}

pub fn rank_downloaded(models: &mut [Downloaded]) {
    models.sort_by_key(|m| (m.fitness.rank(), std::cmp::Reverse(m.size)));
}

/// Whether a repository belongs into a list that nobody has searched for:
/// some of the most downloaded say in their name that they were changed to
/// refuse nothing. Who searches for them finds them.
pub fn for_everybody(repo: &str) -> bool {
    let name = repo.to_ascii_lowercase();
    !["uncensored", "abliterated", "heretic", "nsfw", "unfiltered"]
        .iter()
        .any(|w| name.contains(w))
}

/// The room a download needs, and the disk has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Room {
    /// Bytes still to fetch.
    pub need: u64,
    pub free: Option<u64>,
}

impl Room {
    pub fn is_there(self) -> bool {
        self.need == 0 || self.free.is_none_or(|f| self.need < f)
    }

    /// More than half of what is free: not without a question.
    pub fn is_much(self) -> bool {
        self.free.is_some_and(|f| self.need > f / 2)
    }
}

/// `5.4 GB`, `320 MB`: as shops and web pages count.
pub fn size(bytes: u64) -> String {
    let gb = bytes as f64 / 1e9;
    if gb >= 99.5 {
        format!("{gb:.0} GB")
    } else if gb >= 0.95 {
        format!("{gb:.1} GB")
    } else {
        format!("{:.0} MB", bytes as f64 / 1e6)
    }
}

/// What a computer is good for, when files of `any` bytes fit with 32K of
/// context, and `card` of them wholly on a graphics card.
pub fn good_for(any: u64, card: Option<u64>) -> String {
    if any < 1_500_000_000 {
        return "That is too little for agent work: only very small models run here.".into();
    }
    let mut s = format!(
        "Models of up to about {} run here with room for agent work",
        size(any)
    );
    match card.filter(|c| *c >= 500_000_000) {
        Some(c) if c >= any => s.push_str(", on the graphics card, which is fast."),
        Some(c) => s.push_str(&format!(
            ", those up to {} on the graphics card, which is much faster.",
            size(c)
        )),
        None => s.push_str(". Without a graphics card for it, answers come slowly."),
    }
    if any < 8_000_000_000 {
        s.push_str(
            " Models of this size answer questions well enough, but make mistakes in longer work.",
        );
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(toml: &str) -> Config {
        Config::parse(toml, Path::new("config.toml")).expect("a config")
    }

    fn service(name: &str) -> Target {
        let s = SERVICES.iter().find(|s| s.name == name).expect("listed");
        Target::Service(s)
    }

    fn checked(target: Target, base_url: Option<&str>) -> Checked {
        Checked {
            target,
            base_url: base_url.map(str::to_owned),
            only_model: None,
        }
    }

    /// The config after `target` was written into `before`.
    fn written(before: &str, c: &Checked, keyed: bool) -> (String, Config, String) {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("config.toml");
        std::fs::write(&file, before).expect("write");
        let (name, next) = write_provider(&file, &config(before), c, keyed).expect("written");
        let text = std::fs::read_to_string(&file).expect("read");
        (name, config(&text), next)
    }

    #[test]
    fn an_address_is_understood_as_people_type_it() {
        let two = |a: &str| vec![format!("{a}/v1"), a.to_owned()];
        for (typed, want) in [
            ("localhost:11434", two("http://localhost:11434")),
            (" box/ ", two("http://box")),
            ("nas.local:8080", two("http://nas.local:8080")),
            ("192.168.1.5:8000", two("http://192.168.1.5:8000")),
            ("ai.example.com", two("https://ai.example.com")),
            ("http://ai.example.com", two("http://ai.example.com")),
            ("[::1]:8080", two("http://[::1]:8080")),
            (
                "https://ai.example.com/openai/v1/",
                vec!["https://ai.example.com/openai/v1".to_owned()],
            ),
        ] {
            assert_eq!(addresses(typed), want, "{typed}");
        }
        for none in ["", "  ", "two words", "http://", "://x", "/v1"] {
            assert_eq!(addresses(none), Vec::<String>::new(), "{none}");
        }
        for (address, open) in [
            ("http://box:1/v1", true),
            ("http://ai.example.com", true),
            ("http://localhost:1/v1", false),
            ("http://127.0.0.1:1", false),
            ("http://[::1]:8080/v1", false),
            ("https://ai.example.com", false),
        ] {
            assert_eq!(is_open(address), open, "{address}");
        }
    }

    #[test]
    fn a_key_becomes_a_provider() {
        let (name, c, next) = written("", &checked(service("anthropic"), None), true);
        assert_eq!(name, "anthropic");
        let p = &c.agents.providers["anthropic"];
        assert_eq!(p.kind, ProviderKind::Anthropic);
        assert_eq!(p.base_url, None);
        assert_eq!(p.key.as_ref().map(|k| k.name()), Some("anthropic"));
        let default = &c.agents.profiles["default"];
        assert_eq!(default.provider.as_deref(), Some("anthropic"));
        assert_eq!(next, "New conversations use anthropic.");
        // A service by its address, a server by its host, without a key.
        let url = "https://openrouter.ai/api/v1";
        let (_, c, _) = written("", &checked(service("openrouter"), Some(url)), true);
        assert_eq!(
            c.agents.providers["openrouter"].base_url.as_deref(),
            Some(url)
        );
        let server = Target::Server("box:8080".into());
        let url = "http://box:8080/v1";
        let (name, c, _) = written("", &checked(server, Some(url)), false);
        assert_eq!(name, "box");
        assert_eq!(c.agents.providers["box"].key, None);
        assert_eq!(c.agents.providers["box"].base_url.as_deref(), Some(url));
    }

    #[test]
    fn what_the_config_has_is_used_and_kept() {
        // The provider is there and only wants its key, at its own address.
        let before = "[agents.providers.work]\nkind = \"anthropic\"\nmax-tokens = 5\n\
                      base-url = \"https://proxy.example.com\"\nkey = \"keyring:mine\"\n";
        let own = |toml: &str, name: &str| {
            let p = &config(toml).agents.providers[name];
            Configured::new(name, p, Standing::NoKey)
        };
        let target = Target::Configured(own(before, "work"));
        let (kind, urls) = target.addresses(&config(before));
        assert_eq!(kind, ProviderKind::Anthropic);
        assert_eq!(urls, [Some("https://proxy.example.com".to_owned())]);
        // Not to where it has been moved since the page was drawn.
        let moved = before.replace("proxy.example", "other.example");
        assert!(target.addresses(&config(&moved)).1.is_empty());
        let c = checked(target, Some("https://proxy.example.com"));
        assert_eq!(key_name(&config(before), &c), "mine");
        let (name, after, _) = written(before, &c, true);
        assert_eq!(name, "work");
        assert_eq!(after.agents.providers.len(), 1);
        assert_eq!(after.agents.providers["work"].max_tokens, Some(5));
        // The company's own address, written out, is the company.
        let before = "[agents.providers.mine]\nkind = \"anthropic\"\n\
                      base-url = \"https://api.anthropic.com/\"\n";
        assert_eq!(
            of_service(&[own(before, "mine")], &SERVICES[0]).map(|p| p.name.as_str()),
            Some("mine")
        );
        let (name, after, _) = written(before, &checked(service("anthropic"), None), true);
        assert_eq!((name.as_str(), after.agents.providers.len()), ("mine", 1));
        // A server that is there under another kind is no second one.
        let before =
            "[agents.providers.box]\nkind = \"openai\"\nbase-url = \"http://box:8080/v1\"\n";
        let c = checked(
            Target::Server("box:8080".into()),
            Some("http://box:8080/v1"),
        );
        let (name, after, _) = written(before, &c, true);
        assert_eq!((name.as_str(), after.agents.providers.len()), ("box", 1));
        // Another server of the same kind is another provider, and the names
        // that mean something else stay what they are.
        let before = "[agents.providers.openrouter]\nkind = \"openai-compatible\"\n\
                      base-url = \"http://box/v1\"\n\
                      [agents.mcp.x]\nurl = \"http://localhost:1\"\nkey = \"keyring:openrouter-2\"\n";
        let url = "https://openrouter.ai/api/v1";
        let c = checked(service("openrouter"), Some(url));
        assert_eq!(
            service("openrouter").addresses(&config(before)).1,
            [Some(url.to_owned())]
        );
        let (name, after, _) = written(before, &c, true);
        assert_eq!(name, "openrouter-3");
        assert_eq!(
            after.agents.providers["openrouter"].base_url.as_deref(),
            Some("http://box/v1")
        );
        assert_eq!(key_name(&config(before), &c), "openrouter-3");
    }

    /// A key typed for a company goes to that company, and not to what the
    /// config has of its kind at another address.
    #[test]
    fn a_key_goes_nowhere_else() {
        for (name, kind) in [("anthropic", "anthropic"), ("openai", "openai")] {
            let before = format!(
                "[agents.providers.{name}]\nkind = \"{kind}\"\nbase-url = \"http://box/v1\"\n"
            );
            let target = service(name);
            assert_eq!(target.addresses(&config(&before)).1, [None], "{name}");
            let c = checked(target, None);
            assert_eq!(key_name(&config(&before), &c), format!("{name}-2"));
            let (new, after, _) = written(&before, &c, true);
            assert_eq!(new, format!("{name}-2"));
            assert_eq!(after.agents.providers[name].key, None);
        }
    }

    /// What was chosen for new conversations stays; who has chosen nothing
    /// gets the new one.
    #[test]
    fn the_default_is_only_written_where_there_is_none() {
        let cloud = "[agents.providers.cloud]\nkind = \"kimi\"\nkey = \"keyring:c\"\n";
        let provider = |c: &Config, profile: &str| {
            c.agents
                .profiles
                .get(profile)
                .and_then(|p| p.provider.clone())
        };
        let new = checked(service("openai"), None);
        let (_, c, next) = written(cloud, &new, true);
        assert_eq!(provider(&c, "default").as_deref(), Some("openai"));
        assert!(next.contains("use openai"), "{next}");
        let chosen = format!("{cloud}[agents.profiles.default]\nprovider = \"cloud\"\n");
        let (_, c, next) = written(&chosen, &new, true);
        assert_eq!(provider(&c, "default").as_deref(), Some("cloud"));
        assert_eq!(next, "New conversations still begin with cloud.");
        // The name of nothing is no choice: every conversation ended there.
        let gone = format!("{cloud}[agents.profiles.default]\nprovider = \"typo\"\n");
        let (_, c, next) = written(&gone, &new, true);
        assert_eq!(provider(&c, "default").as_deref(), Some("openai"));
        assert!(next.contains("use openai"), "{next}");
        // A downloaded model needs no table to be one.
        let local = "[agents.profiles.default]\nprovider = \"local\"\n";
        let (_, c, _) = written(local, &new, true);
        assert_eq!(provider(&c, "default").as_deref(), Some("local"));
        // Two already: that is asked each time.
        let two = format!("{cloud}[agents.providers.box]\nkind = \"local\"\n");
        let (_, c, next) = written(&two, &new, true);
        assert_eq!(provider(&c, "default"), None);
        assert!(next.contains("asks which provider"), "{next}");
        // The user's own default profile, and one in short form.
        let mine =
            "agents = { default-profile = \"mine\", profiles = { mine = { model = \"m\" } } }\n";
        let (_, c, _) = written(mine, &new, true);
        assert_eq!(provider(&c, "mine").as_deref(), Some("openai"));
        assert_eq!(c.agents.profiles["mine"].model.as_deref(), Some("m"));
    }

    #[test]
    fn the_name_local_can_be_taken() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("config.toml");
        let before = "[agents.providers.local]\nkind = \"openai-compatible\"\nbase-url = \"http://box/v1\"\n";
        std::fs::write(&file, before).expect("write");
        assert_eq!(
            write_router(&file, &config(before)).as_deref(),
            Ok("this-computer")
        );
        let after = config(&std::fs::read_to_string(&file).expect("read"));
        assert_eq!(
            after.agents.providers["this-computer"].kind,
            ProviderKind::Local
        );
        assert_eq!(after.agents.providers.len(), 2);
    }

    #[test]
    fn a_broken_config_is_left_alone() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("config.toml");
        std::fs::write(&file, "agents = [").expect("write");
        let c = checked(service("openai"), None);
        assert!(write_provider(&file, &Config::default(), &c, true).is_err());
        assert_eq!(std::fs::read_to_string(&file).expect("read"), "agents = [");
    }

    #[test]
    fn the_best_model_for_this_computer_comes_first() {
        let f = |placement, context, tools| Fitness {
            placement,
            context,
            tools,
        };
        let part = Placement::Partial {
            gpu_layers: 3,
            layers: 9,
        };
        // As they should come; the Hub gives them in any order.
        let best = [
            f(Placement::Gpu, 65_536, true),
            f(part, 32_768, true),
            f(Placement::Cpu, 32_768, true),
            f(Placement::Gpu, 16_384, true),
            f(Placement::Gpu, 8_192, true),
            f(Placement::Gpu, 65_536, false),
            f(Placement::TooBig, 65_536, true),
        ];
        let mut models: Vec<Downloaded> = best
            .iter()
            .rev()
            .enumerate()
            .map(|(i, f)| Downloaded {
                id: i.to_string(),
                size: 1,
                fitness: *f,
            })
            .collect();
        rank_downloaded(&mut models);
        let got: Vec<Fitness> = models.iter().map(|m| m.fitness).collect();
        assert_eq!(got, best);
        assert!(best[4].words().starts_with("for short talks only"));
        assert!(best[5].words().starts_with("can talk, but hardly"));
        assert_eq!(best[6].words(), "too large for this computer");
    }

    #[test]
    fn a_first_list_is_for_everybody() {
        assert!(for_everybody("org/Coder-9B-GGUF"));
        for changed in ["a/M-Uncensored-GGUF", "a/M-abliterated", "a/M-Heretic-v2"] {
            assert!(!for_everybody(changed), "{changed}");
        }
    }

    #[test]
    fn sizes_and_rooms() {
        assert_eq!(size(5_432_000_000), "5.4 GB");
        assert_eq!(size(320_400_000), "320 MB");
        assert_eq!(size(190_000_000_000), "190 GB");
        let room = |need, free| Room { need, free };
        assert!(room(5, Some(11)).is_there() && !room(5, Some(11)).is_much());
        assert!(room(6, Some(11)).is_much() && !room(11, Some(11)).is_there());
        assert!(room(0, Some(0)).is_there(), "all of it is here");
        assert!(room(6, None).is_there() && !room(6, None).is_much());
        assert!(good_for(1_000_000_000, None).contains("too little"));
        let small = good_for(5_000_000_000, None);
        assert!(
            small.contains("slowly") && small.contains("mistakes"),
            "{small}"
        );
        let big = good_for(20_000_000_000, Some(20_000_000_000));
        assert!(
            big.contains("which is fast") && !big.contains("mistakes"),
            "{big}"
        );
    }
}
