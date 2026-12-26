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
pub(crate) const NAME: &str = "local";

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
    // As it would be written, with the defaults for all else.
    let written = serde_json::json!({"kind": "local"});
    let Ok(provider) = serde_json::from_value::<ProviderConfig>(written) else {
        return;
    };
    let before: Vec<String> = agents.providers.keys().cloned().collect();
    agents.providers.insert(NAME.into(), provider);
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

/// The agents' settings with the provider, for a command.
pub(crate) fn with(config: &Config) -> AgentsConfig {
    let mut agents = config.agents.clone();
    if wanted(&agents) {
        let cache = crate::models::cache_of(config);
        add(
            &mut agents,
            &termos_models::catalog::chats(&cache, &config.models.servers),
        );
    }
    agents
}

/// The same for a window, which the whole desktop waits for: `None` when
/// nothing changes, or when the cache takes too long (a network folder that
/// is gone).
pub(crate) fn soon(config: &Config) -> Option<AgentsConfig> {
    if !wanted(&config.agents) {
        return None;
    }
    let (tx, rx) = mpsc::channel();
    let config = config.clone();
    std::thread::spawn(move || {
        let _ = tx.send((with(&config), config));
    });
    match rx.recv_timeout(SOON) {
        Ok((agents, config)) => (agents != config.agents).then_some(agents),
        Err(_) => {
            tracing::warn!("the folder of downloaded models does not answer");
            None
        }
    }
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
