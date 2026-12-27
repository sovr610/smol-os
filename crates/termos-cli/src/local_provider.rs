// SPDX-License-Identifier: GPL-3.0-or-later
//! A downloaded chat model is a provider without settings (D-148): `local`
//! is there for TermOS's agent windows and `termos agent ask` when the
//! cache has such a model and the config names no local provider. Not for
//! the harness: a download must not change where its tasks go.

use std::sync::mpsc;
use std::time::Duration;

use termos_core::config::Config;
use termos_core::config::agents::{AgentsConfig, ProviderConfig, ProviderKind};

/// The provider's name.
pub(crate) const NAME: &str = termos_center::start_data::LOCAL;

/// How long a window may wait for the look into the cache. It is a list of
/// folders and, once for each model, the start of a file.
const SOON: Duration = Duration::from_millis(1500);

/// Whether the config leaves room for it: none is configured already, under
/// whatever name, and the name means nothing else.
fn wanted(agents: &AgentsConfig) -> bool {
    !agents.providers.contains_key(NAME)
        && !agents
            .providers
            .values()
            .any(|p| p.kind == ProviderKind::Local)
}

/// `agents` with the provider, when `models` (the chat models there are) are
/// some. Nothing changes for who has chosen already: a profile's provider,
/// or the only one configured, is still taken without a question.
fn add(agents: &mut AgentsConfig, models: &[String]) {
    if models.is_empty() || !wanted(agents) {
        return;
    }
    let before: Vec<String> = agents.providers.keys().cloned().collect();
    let router = ProviderConfig::new(ProviderKind::Local);
    agents.providers.insert(NAME.into(), router);
    let (provider, model) = match (before.as_slice(), models) {
        // It is the only one, and has the one model.
        ([], [model]) => (NAME, Some(model)),
        ([], _) => (NAME, None),
        ([only], _) => (only.as_str(), None),
        // More than one: asked as before, with one more to choose.
        _ => return,
    };
    agents.profiles.entry("default".into()).or_default();
    for p in agents.profiles.values_mut() {
        if p.provider.is_none() {
            p.provider = Some(provider.to_owned());
            if p.model.is_none() {
                p.model = model.cloned();
            }
        }
    }
}

/// The downloaded models that answer a chat.
pub(crate) fn models(config: &Config) -> Vec<String> {
    let cache = crate::models::cache_of(config);
    termos_models::catalog::chats(&cache, &config.models.servers)
}

/// The same for what the whole desktop waits for. `None`: the cache takes too
/// long (a network folder that is gone).
pub(crate) fn models_soon(config: &Config) -> Option<Vec<String>> {
    let (tx, rx) = mpsc::channel();
    let asked = config.clone();
    std::thread::spawn(move || {
        let _ = tx.send(models(&asked));
    });
    let models = rx.recv_timeout(SOON).ok();
    if models.is_none() {
        tracing::warn!("the folder of downloaded models does not answer");
    }
    models
}

/// The agents' settings with the provider, for a command.
pub(crate) fn with(config: &Config) -> AgentsConfig {
    let mut agents = config.agents.clone();
    if wanted(&agents) {
        add(&mut agents, &models(config));
    }
    agents
}

/// The same for a window, which the whole desktop waits for. `None`: no
/// provider there is could work, so there is nothing an agent window could
/// do (D-153). Where the cache takes too long, the window finds out.
pub(crate) fn soon(config: &Config, profile: &str) -> Option<AgentsConfig> {
    // Asked only where it matters: it takes a moment.
    let names_router = chosen(&config.agents, profile)
        .and_then(|p| config.agents.providers.get(p))
        .is_none_or(termos_ai::provider::uses_router);
    if !wanted(&config.agents) && !names_router {
        return can_work(&config.agents, profile, false).then(|| config.agents.clone());
    }
    let Some(models) = models_soon(config) else {
        return Some(config.agents.clone());
    };
    let mut agents = config.agents.clone();
    add(&mut agents, &models);
    can_work(&agents, profile, !models.is_empty()).then_some(agents)
}

/// Whether a new conversation uses the downloaded models, unasked.
pub(crate) fn is_taken(config: &Config) -> bool {
    let agents = with(config);
    chosen(&agents, &agents.default_profile)
        .and_then(|p| agents.providers.get(p))
        .is_some_and(termos_ai::provider::uses_router)
}

/// The provider a window with `profile` takes without a question.
fn chosen<'a>(agents: &'a AgentsConfig, profile: &str) -> Option<&'a String> {
    let named = agents
        .profiles
        .get(profile)
        .and_then(|p| p.provider.as_ref());
    let only = || {
        let mut all = agents.providers.keys();
        all.next().filter(|_| agents.providers.len() == 1)
    };
    named.or_else(only)
}

/// The name of a provider that the default profile takes and nobody has.
pub(crate) fn gone(agents: &AgentsConfig) -> Option<&String> {
    let profile = agents.profiles.get(&agents.default_profile)?;
    let name = profile.provider.as_ref()?;
    // The downloaded models have that name, and may all have been removed.
    (name != NAME && !agents.providers.contains_key(name)).then_some(name)
}

/// Whether an agent window with `profile` leads anywhere: TermOS's router is
/// of no use without a model, nor is a company without a key. Whether a key
/// that has a name is there is found out later: the keyring may take its time.
fn can_work(agents: &AgentsConfig, profile: &str, models: bool) -> bool {
    let works = |p: &ProviderConfig| {
        (models || !termos_ai::provider::uses_router(p))
            && (p.key.is_some() || !termos_ai::provider::needs_key(p.kind))
    };
    match chosen(agents, profile) {
        Some(name) => match agents.providers.get(name) {
            Some(p) => works(p),
            // The start page says what is wrong with the default profile, the
            // window what is wrong with another one.
            None => name != NAME && profile != agents.default_profile,
        },
        None => agents.providers.values().any(works),
    }
}

/// The settings with the provider named, for who has chosen a downloaded
/// model on the start page.
pub(crate) fn named(config: &Config, provider: &str) -> AgentsConfig {
    let mut agents = config.agents.clone();
    if provider == NAME && !agents.providers.contains_key(NAME) {
        let router = ProviderConfig::new(ProviderKind::Local);
        agents.providers.insert(NAME.into(), router);
    }
    agents
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agents(toml: &str) -> AgentsConfig {
        Config::parse(toml, std::path::Path::new("config.toml"))
            .expect("config")
            .agents
    }

    fn after(toml: &str, models: &[&str]) -> AgentsConfig {
        let mut a = agents(toml);
        let models: Vec<String> = models.iter().map(|m| (*m).to_owned()).collect();
        add(&mut a, &models);
        a
    }

    fn chosen(a: &AgentsConfig, profile: &str) -> (Option<String>, Option<String>) {
        let p = &a.profiles[profile];
        (p.provider.clone(), p.model.clone())
    }

    const CLOUD: &str = "[agents.providers.cloud]\nkind = \"anthropic\"\nkey = \"keyring:c\"\n";

    #[test]
    fn a_download_is_a_provider() {
        let some = |s: &str| Some(s.to_owned());
        // Nothing downloaded: nothing there.
        assert_eq!(after("", &[]), agents(""));
        // The only one, and with one model there is nothing to ask.
        let one = after("", &["org/m"]);
        assert_eq!(one.providers[NAME].kind, ProviderKind::Local);
        assert_eq!(chosen(&one, "default"), (some(NAME), some("org/m")));
        // Which of two is asked; a profile's own model stays.
        let two = after(
            "[agents.profiles.mine]\nmodel = \"org/b\"\n",
            &["org/a", "org/b"],
        );
        assert_eq!(chosen(&two, "default"), (some(NAME), None));
        assert_eq!(chosen(&two, "mine"), (some(NAME), some("org/b")));
    }

    /// Where an agent window would lead nowhere, there is the start page.
    #[test]
    fn a_provider_that_cannot_work_is_none() {
        let router = "[agents.providers.box]\nkind = \"local\"\n";
        let served = "[agents.providers.box]\nkind = \"local\"\nbase-url = \"http://box/v1\"\n";
        let named = |p: &str| format!("[agents.profiles.default]\nprovider = \"{p}\"\n");
        for (toml, models, works) in [
            (String::new(), false, false),
            // TermOS's router and nothing to run in it.
            (router.into(), false, false),
            (router.into(), true, true),
            (served.into(), false, true),
            (CLOUD.into(), false, true),
            // Of two, one that works is enough, unless it is not the one that
            // is taken.
            (format!("{CLOUD}{router}"), false, true),
            (format!("{CLOUD}{router}{}", named("box")), false, false),
            (format!("{CLOUD}{router}{}", named("cloud")), false, true),
            // A company wants a key; a server of one's own may not.
            (
                "[agents.providers.openai]\nkind = \"openai\"\n".into(),
                false,
                false,
            ),
            // The models are named, and there are none any more.
            (format!("{CLOUD}{}", named("local")), false, false),
            // The page says what is wrong with a name.
            (format!("{CLOUD}{}", named("typo")), false, false),
            (named("typo"), true, false),
        ] {
            let a = agents(&toml);
            assert_eq!(can_work(&a, "default", models), works, "{models} {toml}");
        }
        // The window that was asked for by name says it itself.
        let mine = format!("{CLOUD}[agents.profiles.mine]\nprovider = \"typo\"\n");
        assert!(can_work(&agents(&mine), "mine", false));
    }

    /// Also where a router of its own leaves nothing to look for.
    #[test]
    fn a_company_without_a_key_is_none_of_a_providers_either() {
        let toml = "[agents.providers.openai]\nkind = \"openai\"\n\
                    [agents.providers.box]\nkind = \"local\"\nbase-url = \"http://box/v1\"\n\
                    [agents.profiles.default]\nprovider = \"openai\"\n";
        let config = |toml: &str| Config::parse(toml, std::path::Path::new("c")).expect("config");
        assert_eq!(soon(&config(toml), "default"), None);
        let keyed = toml.replace("\"openai\"\n[", "\"openai\"\nkey = \"keyring:o\"\n[");
        assert!(soon(&config(&keyed), "default").is_some());
    }

    #[test]
    fn the_name_is_enough_for_who_has_chosen() {
        let config = |toml: &str| Config::parse(toml, std::path::Path::new("c")).expect("config");
        let a = super::named(&config(CLOUD), NAME);
        assert_eq!(a.providers[NAME].kind, ProviderKind::Local);
        assert_eq!(super::named(&config(CLOUD), "cloud"), agents(CLOUD));
        let taken =
            "[agents.providers.local]\nkind = \"openai-compatible\"\nbase-url = \"http://b/v1\"\n";
        assert_eq!(super::named(&config(taken), NAME), agents(taken));
    }

    #[test]
    fn what_was_chosen_stays() {
        let some = |s: &str| Some(s.to_owned());
        // The one provider there was is still taken without a question, and
        // `--provider local` or a profile can take the other.
        let a = after(CLOUD, &["org/m"]);
        assert!(a.providers.contains_key(NAME));
        assert_eq!(chosen(&a, "default"), (some("cloud"), None));
        let a = after(
            &format!("{CLOUD}[agents.profiles.mine]\nprovider = \"cloud\"\n"),
            &["org/m"],
        );
        assert_eq!(chosen(&a, "mine"), (some("cloud"), None));
        // Of several it is one more to choose.
        let a = after(
            &format!("{CLOUD}{}", CLOUD.replace("cloud", "other")),
            &["org/m"],
        );
        assert_eq!(a.providers.len(), 3);
        assert!(a.profiles.is_empty());
        // One is configured, or the name means something else.
        for own in [
            "[agents.providers.box]\nkind = \"local\"\nbase-url = \"http://box:8080/v1\"\n",
            "[agents.providers.local]\nkind = \"openai-compatible\"\nbase-url = \"http://box/v1\"\n",
        ] {
            assert_eq!(after(own, &["org/m"]), agents(own));
        }
    }
}
