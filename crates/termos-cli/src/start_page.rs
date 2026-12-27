// SPDX-License-Identifier: GPL-3.0-or-later
//! What the start page (termos-center, D-153) asks of this computer and the
//! network: the agent CLIs, a key's service, the secret store, the config,
//! the downloaded models and the Hugging Face Hub.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use secrecy::SecretString;
use termos_ai::agent::SecretSlot;
use termos_ai::provider::{self, ErrorKind, ProviderError};
use termos_ai::secrets::{Backend, SecretError};
use termos_center::downloads::{Download, Downloads, State};
use termos_center::start_data::{
    self as data, Checked, Cli, CliState, Configured, Downloaded, Fitness, Machine, Needs, Offer,
    Room, Saved, Setup, Standing, Target,
};
use termos_core::config::Config;
use termos_core::config::agents::{ProviderConfig, ProviderKind};
use termos_core::config::models::Context;
use termos_core::paths::Paths;
use termos_devkit::cli_agents::{Platform, Tool};
use termos_hw::accel::Accelerators;
use termos_models::cache::Cache;
use termos_models::catalog::{self, Kind, ModelRef, Plan};
use termos_models::fit::{self, Placement};
use termos_models::hub::{Found, Hub};
use termos_models::llama;
use tokio::task::JoinSet;

use crate::{accounts_cmd, coding_agents, local_provider, models};

/// How many of the Hub's models are looked at closely: each takes a few
/// requests.
const LOOKED_AT: usize = 12;
/// How many are asked for, as some are of another kind.
const ASKED_FOR: u32 = 40;
/// How many are looked at at once.
const AT_ONCE: usize = 4;

/// The start page's work, on this computer.
pub(crate) struct Live {
    pub(crate) paths: Paths,
    pub(crate) config_file: PathBuf,
    pub(crate) secrets: Arc<SecretSlot>,
    pub(crate) downloads: Downloads,
    /// The server's, for a word when a download is done.
    pub(crate) socket: Option<PathBuf>,
}

fn runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("cannot start: {e}"))
}

/// What a machine has, for its owner.
fn has(hw: &Accelerators, gpu: bool) -> String {
    let gib = |b: u64| format!("{:.0} GB", b as f64 / f64::from(1u32 << 30));
    let mut s = format!(
        "This computer has {} of memory, {} of it free",
        gib(hw.memory_total),
        gib(hw.memory_available)
    );
    if hw.unified_memory {
        s.push_str(", which its graphics share");
    } else {
        let cards: Vec<String> = hw
            .gpus
            .iter()
            .map(|g| match g.total {
                Some(t) => format!("{} ({})", g.name, gib(t)),
                None => g.name.clone(),
            })
            .collect();
        if cards.is_empty() || !gpu {
            s.push_str(", and no graphics card that models can use");
        } else {
            s.push_str(&format!(", and the graphics card {}", cards.join(" and ")));
        }
    }
    s + "."
}

/// What a computer can run, with 32K of context, of a typical model whose
/// layers all see the whole context; the newest ones need less.
fn good_for(hw: &Accelerators, gpu: bool) -> (u64, String) {
    let typical = fit::Shape::plain(32, 8, 128, 128, None);
    let most = |ok: &dyn Fn(Placement) -> bool| {
        fit::largest(&typical, Context::Tokens(32_768), hw, gpu, |_, p| ok(p))
    };
    let any = most(&|p| p != Placement::TooBig);
    let card =
        (gpu && (hw.best_gpu_free().is_some() || hw.metal)).then(|| most(&|p| p == Placement::Gpu));
    (any, data::good_for(any, card))
}

/// Why a service did not take a key, for who has just typed it.
fn why(target: &Target, tried: &str, e: &ProviderError) -> String {
    let who = target.title();
    let words = match (e.kind, target) {
        (ErrorKind::Auth, _) if e.status == Some(403) => {
            format!("{who} knows the key, but does not let it list models")
        }
        (ErrorKind::Auth, Target::Service(s)) if s.kind == ProviderKind::Kimi => format!(
            "{who} does not know this key. One made for its platform in China belongs to \
             https://api.moonshot.cn/v1: choose “Another server” for that"
        ),
        (ErrorKind::Auth, _) => {
            format!("{who} does not know this key. Copy it again, all of it")
        }
        (ErrorKind::NoCredit, _) => {
            format!("The account at {who} has no credit left. Add some there, then try again")
        }
        (ErrorKind::RateLimited | ErrorKind::Server, _) => {
            format!("{who} does not answer just now. Try again in a little while")
        }
        (ErrorKind::Network, Target::Service(_)) => {
            format!("TermOS cannot reach {who}. Is this computer online?")
        }
        (ErrorKind::Network, _) => {
            format!("Nothing answers at {tried}. Is the server running, and the address right?")
        }
        (_, Target::Server(_) | Target::Configured(_)) => format!(
            "What answers at {tried} does not list its models. The address often ends in /v1"
        ),
        _ => format!("{who} gave an answer that TermOS does not understand"),
    };
    let dot = if words.ends_with(['?', '.']) { "" } else { "." };
    format!("{words}{dot} Nothing was stored. (It said: {e})")
}

/// Whether the address is of something else than a server for models: then
/// the next one is tried.
fn is_elsewhere(e: &ProviderError) -> bool {
    e.status == Some(404) || matches!(e.kind, ErrorKind::Protocol | ErrorKind::Request)
}

/// Whether a chat can be had with it, as far as the Hub's list says.
fn talks(f: &Found) -> bool {
    f.pipeline_tag.as_deref().is_none_or(|t| {
        matches!(
            t,
            "text-generation"
                | "image-text-to-text"
                | "any-to-any"
                | "audio-text-to-text"
                | "video-text-to-text"
                | "text2text-generation"
                | "question-answering"
        )
    })
}

fn fitness(e: &fit::Estimate, p: Placement, tools: bool) -> Fitness {
    Fitness {
        placement: p,
        context: e.context,
        tools,
    }
}

fn offer(found: Option<&Found>, plan: Plan) -> Option<Offer> {
    let Kind::Gguf { file } = &plan.kind else {
        return None;
    };
    let choice = plan.choices.iter().find(|c| c.file == *file)?;
    let fitness = fitness(&choice.estimate, choice.placement, plan.tools);
    plan.chat.then(|| Offer {
        size: plan.bytes(),
        licence: found.and_then(Found::licence).map(str::to_owned),
        gated: found.is_some_and(Found::is_gated),
        fitness,
        plan: Arc::new(plan),
    })
}

/// Bytes of `plan` that are not in the cache yet.
fn missing(cache: &Cache, plan: &Plan) -> u64 {
    let blobs = cache.repo_dir(&plan.repo).join("blobs");
    let there = |p: &Path| std::fs::metadata(p).map_or(0, |m| m.len());
    plan.files
        .iter()
        .map(|f| {
            let blob = blobs.join(f.etag());
            let part = there(&blob).max(there(&blob.with_extension("incomplete")));
            f.size.saturating_sub(part)
        })
        .sum()
}

impl Live {
    fn config(&self) -> Result<Config, String> {
        Config::load(&self.config_file)
            .map_err(|e| format!("Your settings have an error, which has to be mended first: {e}"))
    }

    /// The config, or the defaults: what only looks need not fail over it.
    fn config_or_default(&self) -> Config {
        self.config().unwrap_or_default()
    }

    /// The Hub, as who the config or the environment says. A token that is in
    /// a locked file is left out: most models want none.
    fn hub(&self, config: &Config) -> Result<Hub, String> {
        let stored = config
            .models
            .token
            .as_ref()
            .and_then(|r| self.secrets.get().get(r.name()).ok());
        let given = || {
            let t = std::env::var("HF_TOKEN").ok().filter(|t| !t.is_empty());
            t.map(SecretString::from)
        };
        Hub::new(stored.or_else(given)).map_err(|e| e.to_string())
    }

    async fn try_key(
        &self,
        target: &Target,
        key: Option<&SecretString>,
        config: &Config,
    ) -> Result<Checked, String> {
        let (kind, urls) = target.addresses(config);
        let mut first = None;
        for url in urls {
            let mut cfg = ProviderConfig::new(kind);
            cfg.base_url.clone_from(&url);
            let shown = url.clone().unwrap_or_default();
            let models = match provider::build(target.title(), &cfg, key.cloned()) {
                Ok(p) => p.list_models().await,
                Err(e) => Err(e),
            };
            match models {
                Ok(m) if m.is_empty() => {
                    return Err(format!(
                        "{} answers, but it has no models yet. Load one there, then try again.",
                        target.title()
                    ));
                }
                Ok(m) => {
                    if let (Target::Service(s), Some(key)) = (target, key)
                        && let Some(door) = s.opened_by_key
                        && url.as_deref() == s.base_url
                    {
                        provider::check::key_opens(door, key)
                            .await
                            .map_err(|e| why(target, door, &e))?;
                    }
                    let only = match m.as_slice() {
                        [one] => Some(one.id.clone()),
                        _ => None,
                    };
                    return Ok(Checked {
                        target: target.clone(),
                        base_url: url,
                        only_model: only,
                    });
                }
                Err(e) => {
                    let elsewhere = is_elsewhere(&e);
                    first.get_or_insert_with(|| why(target, &shown, &e));
                    if !elsewhere {
                        break;
                    }
                }
            }
        }
        Err(first.unwrap_or_else(|| "Your settings have changed: go back and choose again.".into()))
    }

    async fn look_at(
        &self,
        hub: &Hub,
        found: Vec<Found>,
        config: &Config,
        looked_at: &(dyn Fn(usize, usize) -> bool + Sync),
    ) -> Result<Vec<Offer>, String> {
        let hw = Arc::new(models::hardware());
        let gpu = llama::uses_gpu(models::build_of(config, &hw));
        let of = found.len();
        let mut waiting = found.into_iter().enumerate();
        let mut running = JoinSet::new();
        let mut offers: Vec<(usize, Offer)> = Vec::new();
        let (mut done, mut failed) = (0, None);
        loop {
            while running.len() < AT_ONCE
                && let Some((n, f)) = waiting.next()
            {
                let (hub, hw) = (hub.clone(), Arc::clone(&hw));
                let context = config.models.context;
                running.spawn(async move {
                    let r = ModelRef::parse(&f.id, None)?;
                    let plan = match catalog::look(&hub, &r, &hw, gpu, context).await {
                        // It has no files that TermOS can run.
                        Err(catalog::PlanError::Choice(_)) => return Ok(None),
                        went => went.map_err(|e| e.to_string())?,
                    };
                    Ok::<_, String>(offer(Some(&f), plan).map(|o| (n, o)))
                });
            }
            let Some(went) = running.join_next().await else {
                break;
            };
            done += 1;
            match went.map_err(|e| e.to_string()).and_then(|r| r) {
                Ok(o) => offers.extend(o),
                Err(e) => failed = Some(e),
            }
            if !looked_at(done, of) {
                return Ok(Vec::new());
            }
        }
        if let (true, Some(e)) = (offers.is_empty(), failed) {
            return Err(format!("The Hub did not say more of these models: {e}"));
        }
        offers.sort_by_key(|(n, _)| *n);
        let mut offers: Vec<Offer> = offers.into_iter().map(|(_, o)| o).collect();
        data::rank_offers(&mut offers);
        Ok(offers)
    }
}

impl Setup for Live {
    fn clis(&self) -> Vec<Cli> {
        let accounts = coding_agents::accounts(&self.paths).ok();
        let state = |tool: Tool| {
            let account = accounts.as_ref().map(|a| a.active(tool));
            let state = match coding_agents::program_of(&self.paths, tool) {
                None if !coding_agents::tool_supported(tool, Platform::here()) => {
                    CliState::Unsupported
                }
                None => CliState::Missing,
                Some(program) => match &account {
                    Some(a) => {
                        let s = accounts_cmd::auth_status(&program, a);
                        match s.signed_in {
                            true => CliState::SignedIn(
                                s.line().trim_start_matches("signed in: ").to_owned(),
                            ),
                            false if s.method == "no answer" => CliState::Unknown,
                            false => CliState::SignedOut,
                        }
                    }
                    None => CliState::Unknown,
                },
            };
            Cli {
                name: tool.name(),
                title: tool.title(),
                account: account.map_or_else(|| "default".to_owned(), |a| a.name),
                state,
            }
        };
        // Each is a program that takes a second.
        std::thread::scope(|t| {
            let all = Tool::ALL.map(|tool| t.spawn(move || state(tool)));
            all.into_iter().filter_map(|h| h.join().ok()).collect()
        })
    }

    fn providers(&self) -> Vec<Configured> {
        let config = self.config_or_default();
        let keyed = |p: &ProviderConfig| match &p.key {
            // A file that is locked may have it.
            Some(k) => !matches!(
                self.secrets.get().find(k.name()),
                Err(SecretError::NotFound(_))
            ),
            None => !provider::needs_key(p.kind),
        };
        let router = !local_provider::models(&config).is_empty();
        let state = |p: &ProviderConfig| {
            if provider::uses_router(p) && !router {
                Standing::NoModel
            } else if keyed(p) {
                Standing::Ready
            } else {
                Standing::NoKey
            }
        };
        let agents = local_provider::with(&config);
        let all = agents.providers.iter();
        let mut all: Vec<_> = all.map(|(n, p)| Configured::new(n, p, state(p))).collect();
        all.extend(local_provider::gone(&agents).map(|name| Configured {
            name: name.clone(),
            address: String::new(),
            state: Standing::Gone,
        }));
        all
    }

    fn check(&self, target: &Target, key: Option<&SecretString>) -> Result<Checked, String> {
        let config = self.config()?;
        runtime()?.block_on(self.try_key(target, key, &config))
    }

    fn store_needs(&self) -> Needs {
        let store = self.secrets.get();
        match store.backend() {
            Backend::Keyring => Needs::Nothing,
            Backend::File if store.is_locked() => Needs::Passphrase,
            Backend::File if store.file_exists() => Needs::Nothing,
            Backend::File => Needs::NewPassphrase,
        }
    }

    fn open_store(&self, needs: Needs, passphrase: SecretString) -> Result<(), String> {
        let store = self.secrets.get();
        let went = match needs {
            Needs::Nothing => Ok(()),
            Needs::Passphrase => store.unlock(passphrase),
            Needs::NewPassphrase if store.file_exists() => {
                return Err(
                    "Another window has just made the file with your keys, with the passphrase typed \
                     there. Press Enter: the key goes into that file."
                        .into(),
                );
            }
            Needs::NewPassphrase => store.create(passphrase),
        };
        went.map_err(|e| match e {
            SecretError::BadPassphrase => {
                "That is not the passphrase of the file with your keys.".into()
            }
            e => e.to_string(),
        })
    }

    fn save(&self, checked: &Checked, key: Option<SecretString>) -> Result<Saved, String> {
        let config = self.config()?;
        let keyed = key.is_some();
        let mut said = String::new();
        if let Some(key) = key {
            let name = data::key_name(&config, checked);
            let store = self.secrets.get();
            store
                .set(&name, key)
                .map_err(|e| format!("The key could not be stored: {e}"))?;
            said = format!("It is stored in {}, as {name}. ", store.stored_in());
        }
        let (provider, next) = data::write_provider(&self.config_file, &config, checked, keyed)
            .map_err(|e| {
                format!("The key works. {said}But config.toml could not be changed: {e}")
            })?;
        said.push_str(&next);
        Ok(Saved {
            provider,
            model: checked.only_model.clone(),
            said,
        })
    }

    fn machine(&self) -> Machine {
        let config = self.config_or_default();
        let hw = models::hardware();
        let gpu = llama::uses_gpu(models::build_of(&config, &hw));
        let cache = models::cache_of(&config);
        let mut here: Vec<Downloaded> = catalog::scan(&cache, &config.models.servers)
            .into_iter()
            // What a server of the user's runs is for that to say.
            .filter(|m| matches!(m.kind, Kind::Gguf { .. }) && m.is_chat())
            .map(|m| {
                let shape = m.shape();
                let (e, p) = fit::choose(m.size, shape.as_ref(), config.models.context, &hw, gpu);
                let tools = m.header().is_none_or(|h| h.has_tools());
                Downloaded {
                    size: m.size,
                    fitness: fitness(&e, p, tools),
                    id: m.id,
                }
            })
            .collect();
        data::rank_downloaded(&mut here);
        Machine {
            has: has(&hw, gpu),
            good_for: good_for(&hw, gpu).1,
            models: here,
            codex: coding_agents::program_of(&self.paths, Tool::Codex).is_some(),
        }
    }

    fn local_provider(&self) -> Result<String, String> {
        let config = self.config()?;
        let providers = &config.agents.providers;
        if let Some((name, _)) = providers.iter().find(|(_, p)| provider::uses_router(p)) {
            return Ok(name.clone());
        }
        if !providers.contains_key(local_provider::NAME) {
            // It needs no settings (D-148).
            return Ok(local_provider::NAME.to_owned());
        }
        data::write_router(&self.config_file, &config)
    }

    fn search(
        &self,
        query: &str,
        looked_at: &(dyn Fn(usize, usize) -> bool + Sync),
    ) -> Result<Vec<Offer>, String> {
        let config = self.config_or_default();
        let hub = self.hub(&config)?;
        let hw = models::hardware();
        let gpu = llama::uses_gpu(models::build_of(&config, &hw));
        runtime()?.block_on(async {
            let offline = |e| format!("The Hugging Face Hub cannot be asked: {e}");
            let mut found = if query.is_empty() {
                // The most downloaded are large. Four bits for each of a
                // model's numbers are usual: 0.6 GB for a billion.
                let billions = (good_for(&hw, gpu).0 / 600_000_000).max(1);
                let most = Some(billions);
                match hub.search_up_to("", true, ASKED_FOR, most).await {
                    // It does not know how large they are, or so it seems.
                    Ok(none) if none.is_empty() => hub.search("", true, ASKED_FOR).await,
                    went => went,
                }
            } else {
                hub.search(query, true, ASKED_FOR).await
            }
            .map_err(offline)?;
            found.retain(|f| talks(f) && (!query.is_empty() || data::for_everybody(&f.id)));
            found.truncate(LOOKED_AT);
            if !looked_at(0, found.len()) {
                return Ok(Vec::new());
            }
            let mut offers = self.look_at(&hub, found, &config, looked_at).await?;
            // Who has asked for a model hears that it is too large.
            offers.retain(|o| o.fitness.fits() || !query.is_empty());
            Ok(offers)
        })
    }

    fn room(&self, plan: &Plan) -> Room {
        let cache = models::cache_of(&self.config_or_default());
        Room {
            need: missing(&cache, plan),
            free: termos_hw::disk_free(&cache.dir),
        }
    }

    fn download(&self, plan: &Arc<Plan>) -> Result<(), String> {
        let config = self.config()?;
        let hub = self.hub(&config)?;
        let socket = self.socket.clone();
        let told = move |d: &Download| {
            let (level, text) = match &d.state {
                State::Failed(why) => ("warn", format!("{}: {why}", d.plan.repo)),
                _ => (
                    "info",
                    format!("{} is here: “AI: get started” opens it", d.plan.repo),
                ),
            };
            tell(socket.as_deref(), level, &text);
        };
        self.downloads
            .start(hub, models::cache_of(&config), Arc::clone(plan), told)
    }

    fn id_of(&self, plan: &Plan) -> Option<String> {
        let config = self.config_or_default();
        let all = catalog::scan(&models::cache_of(&config), &config.models.servers);
        let same = |m: &&catalog::LocalModel| m.repo == plan.repo && m.kind == plan.kind;
        all.iter().find(same).map(|m| m.id.clone())
    }
}

/// A notice on the desktop: the window may be closed by now.
fn tell(socket: Option<&Path>, level: &str, text: &str) {
    let (Some(socket), Ok(rt)) = (socket, runtime()) else {
        return;
    };
    let params = serde_json::json!({ "level": level, "text": text });
    let call = termos_core::transport::control_call(socket, "notify.send", Some(params));
    if let Err(e) = rt.block_on(call) {
        tracing::warn!("nobody was told that a download ended: {e}");
    }
}

#[cfg(all(test, feature = "tls"))]
#[path = "../../termos-models/tests/common/mod.rs"]
mod hub;

#[cfg(all(test, feature = "tls"))]
mod tests {
    use super::*;
    use secrecy::ExposeSecret as _;
    use std::io::{Read as _, Write as _};
    use termos_ai::secrets::SecretStore;
    use termos_center::start_data::Service;
    use termos_models::gguf::{self, Value as G};

    const KEY: &str = "sk-canary-page-0123456789";

    fn live(dir: &Path) -> Live {
        let store = SecretStore::with_backend(Backend::File, dir.join("secrets.age"));
        Live {
            paths: Paths {
                config_dir: dir.join("config"),
                state_dir: dir.join("state"),
                runtime_dir: dir.join("run"),
                data_dir: dir.join("data"),
            },
            config_file: dir.join("config.toml"),
            secrets: Arc::new(SecretSlot::with(store.with_work_factor(2))),
            downloads: Downloads::default(),
            socket: None,
        }
    }

    fn standing(l: &Live) -> Vec<(String, Standing)> {
        let all = l.providers().into_iter();
        all.map(|p| (p.name, p.state)).collect()
    }

    fn secret(s: &str) -> SecretString {
        SecretString::from(s.to_owned())
    }

    /// A server that answers `/PATH` as `routes` say: the status and the body
    /// with the right key, and the status without it.
    type Route = (&'static str, u16, &'static str, u16);

    fn server(routes: &'static [Route]) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("addr").to_string();
        std::thread::spawn(move || {
            for mut s in listener.incoming().flatten() {
                let mut buf = [0u8; 8192];
                let n = s.read(&mut buf).unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]).into_owned();
                let path = head.split(' ').nth(1).unwrap_or_default().to_owned();
                let route = routes.iter().find(|r| path.split('?').next() == Some(r.0));
                let (status, body) = match route {
                    Some(r) if head.contains(KEY) => (r.1, r.2.to_owned()),
                    // Some servers repeat what they were sent.
                    Some(r) if r.3 != 200 => (
                        r.3,
                        format!(r#"{{"error":{{"message":"no: {}"}}}}"#, head.len()),
                    ),
                    Some(r) => (200, r.2.to_owned()),
                    None => (404, "<html><title>Hello</title></html>".to_owned()),
                };
                let _ = write!(
                    s,
                    "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        address
    }

    const LIST: &str = r#"{"data":[{"id":"fixture-model"}]}"#;

    /// It lists its models for everybody: that says nothing of a key.
    #[test]
    fn a_key_is_tried_where_only_a_key_opens() {
        let address = server(&[
            ("/api/v1/models", 200, LIST, 200),
            ("/api/v1/key", 200, "{}", 401),
        ]);
        let leaked = |s: String| -> &'static str { Box::leak(s.into_boxed_str()) };
        let service: &'static Service = Box::leak(Box::new(Service {
            name: "open",
            title: "Open",
            kind: ProviderKind::OpenaiCompatible,
            base_url: Some(leaked(format!("http://{address}/api/v1"))),
            keys_at: "https://example.com",
            opened_by_key: Some(leaked(format!("http://{address}/api/v1/key"))),
        }));
        let dir = tempfile::tempdir().expect("tempdir");
        let l = live(dir.path());
        let target = Target::Service(service);
        let e = l
            .check(&target, Some(&secret("sk-wrong")))
            .expect_err("wrong");
        assert!(
            e.contains("Open does not know this key") && e.contains("Nothing was stored"),
            "{e}"
        );
        let ok = l.check(&target, Some(&secret(KEY))).expect("right");
        assert_eq!(ok.only_model.as_deref(), Some("fixture-model"));
        assert_eq!(ok.base_url.as_deref(), service.base_url);
    }

    #[test]
    fn a_server_is_found_below_the_address_that_was_typed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let l = live(dir.path());
        let check = |address: &str, key: Option<&str>| {
            let key = key.map(secret);
            l.check(&Target::Server(address.to_owned()), key.as_ref())
        };
        let below = server(&[("/v1/models", 200, LIST, 200)]);
        let ok = check(&below, None).expect("found");
        assert_eq!(ok.base_url, Some(format!("http://{below}/v1")));
        // Not every server has it there.
        let above = server(&[("/models", 200, LIST, 200)]);
        let ok = check(&above, None).expect("found");
        assert_eq!(ok.base_url, Some(format!("http://{above}")));
        let none = server(&[]);
        let e = check(&none, None).expect_err("no such server");
        assert!(
            e.contains("does not list its models") && e.contains("/v1"),
            "{e}"
        );
        let empty = server(&[("/v1/models", 200, r#"{"data":[]}"#, 200)]);
        let e = check(&empty, None).expect_err("nothing to talk to");
        assert!(e.contains("it has no models yet"), "{e}");
        let locked = server(&[("/v1/models", 200, LIST, 401)]);
        let e = check(&locked, Some("sk-wrong-canary")).expect_err("wrong");
        assert!(
            e.contains("does not know this key") && !e.contains("canary"),
            "{e}"
        );
        let e = check("127.0.0.1:9", None).expect_err("nobody");
        assert!(
            e.contains("Nothing answers at http://127.0.0.1:9/v1"),
            "{e}"
        );
    }

    /// The key goes into the store, and its name into the config.
    #[test]
    fn a_key_is_stored_and_named() {
        let dir = tempfile::tempdir().expect("tempdir");
        let l = live(dir.path());
        assert_eq!(l.store_needs(), Needs::NewPassphrase);
        l.open_store(Needs::NewPassphrase, secret("pass phrase"))
            .expect("made");
        assert_eq!(l.store_needs(), Needs::Nothing);
        let checked = Checked {
            target: Target::Service(&data::SERVICES[1]),
            base_url: None,
            only_model: None,
        };
        let saved = l.save(&checked, Some(secret(KEY))).expect("saved");
        assert_eq!(saved.provider, "openai");
        assert!(
            saved
                .said
                .contains("secrets.age), as openai. New conversations use openai."),
            "{}",
            saved.said
        );
        let text = std::fs::read_to_string(&l.config_file).expect("config");
        assert!(
            text.contains("key = \"keyring:openai\"") && !text.contains(KEY),
            "{text}"
        );
        let stored = l.secrets.get().get("openai").expect("stored");
        assert_eq!(stored.expose_secret(), KEY);
        assert_eq!(standing(&l), [("openai".to_owned(), Standing::Ready)]);
        // Another window was at the same page: its passphrase is not the one
        // that counts.
        let e = l
            .open_store(Needs::NewPassphrase, secret("another one"))
            .expect_err("there already");
        assert!(e.contains("Another window"), "{e}");
        assert_eq!(l.store_needs(), Needs::Nothing);
        // Later, in another process.
        let l = live(dir.path());
        assert_eq!(l.store_needs(), Needs::Passphrase);
        let e = l
            .open_store(Needs::Passphrase, secret("no"))
            .expect_err("wrong");
        assert_eq!(e, "That is not the passphrase of the file with your keys.");
        l.open_store(Needs::Passphrase, secret("pass phrase"))
            .expect("open");
        // A provider whose key is gone is not ready, nor is a company that
        // never had one.
        l.secrets.get().remove("openai").expect("removed");
        std::fs::write(
            &l.config_file,
            text + "[agents.providers.claude]\nkind = \"anthropic\"\n\
                    [agents.providers.box]\nkind = \"openai-compatible\"\nbase-url = \"http://box/v1\"\n\
                    [agents.providers.router]\nkind = \"local\"\n",
        )
        .expect("write");
        let want = [
            ("box", Standing::Ready),
            ("claude", Standing::NoKey),
            ("openai", Standing::NoKey),
            ("router", Standing::NoModel),
        ];
        assert_eq!(standing(&l), want.map(|(n, s)| (n.to_owned(), s)));
        let typo = "[agents.profiles.default]\nprovider = \"typo\"\n";
        std::fs::write(&l.config_file, typo).expect("write");
        assert_eq!(standing(&l), [("typo".to_owned(), Standing::Gone)]);
        // The config is broken: the key is there, and that is said.
        std::fs::write(&l.config_file, "agents = [").expect("write");
        assert!(l.save(&checked, Some(secret(KEY))).is_err());
    }

    fn model(arch: &str, layers: u64, weights: usize) -> Vec<u8> {
        let mut file = gguf::build(
            &[
                ("general.architecture", G::Str(arch.into())),
                ("llama.block_count", G::U64(layers)),
                ("llama.context_length", G::U64(131_072)),
                ("llama.embedding_length", G::U64(512)),
                ("llama.attention.head_count", G::U64(8)),
                ("llama.attention.head_count_kv", G::U64(2)),
                ("tokenizer.chat_template", G::Str("{{ tools }}".into())),
            ],
            0,
        );
        file.extend(std::iter::repeat_n(7u8, weights));
        file
    }

    #[test]
    fn the_hubs_models_are_looked_at_and_ranked() {
        let srv = hub::MockHub::start();
        srv.add(
            "org/a-huge-GGUF",
            "h-Q4_K_M.gguf",
            &model("llama", 9_000_000, 10),
        );
        srv.add("org/b-coder-GGUF", "c-Q4_K_M.gguf", &model("llama", 4, 10));
        srv.add(
            "org/c-embedder-GGUF",
            "e-Q4_K_M.gguf",
            &model("nomic-bert", 4, 10),
        );
        srv.add("org/d-broken-GGUF", "README.md", b"nothing here");
        let dir = tempfile::tempdir().expect("tempdir");
        let l = live(dir.path());
        let hub = Hub::at(&srv.base, None).expect("hub");
        let rt = runtime().expect("runtime");
        let found = rt.block_on(hub.search("org", true, 40)).expect("found");
        assert_eq!(found.len(), 4);
        let seen = std::sync::Mutex::new(Vec::new());
        let looked_at = |n, of| {
            seen.lock().expect("seen").push((n, of));
            true
        };
        let config = Config::default();
        let offers = rt
            .block_on(l.look_at(&hub, found.clone(), &config, &looked_at))
            .expect("offers");
        let names: Vec<&str> = offers.iter().map(|o| o.plan.repo.as_str()).collect();
        // What no computer can run is last; what does not talk is not there.
        assert_eq!(names, ["org/b-coder-GGUF", "org/a-huge-GGUF"]);
        assert!(!offers[1].fitness.fits());
        assert!(offers[0].fitness.fits() && offers[0].fitness.tools);
        assert_eq!(*seen.lock().expect("seen").last().expect("some"), (4, 4));
        // Nobody waits any more: the rest is not asked for.
        let one = |_, _| false;
        let went = rt.block_on(l.look_at(&hub, found, &config, &one));
        assert!(went.expect("no error").is_empty());
        // What is there already is not fetched again.
        let cache = Cache::new(dir.path().join("cache"));
        let plan = &offers[0].plan;
        assert_eq!(missing(&cache, plan), plan.bytes());
        let blobs = cache.repo_dir(&plan.repo).join("blobs");
        std::fs::create_dir_all(&blobs).expect("mkdir");
        let part = blobs
            .join(plan.files[0].etag())
            .with_extension("incomplete");
        std::fs::write(part, [0u8; 7]).expect("write");
        assert_eq!(missing(&cache, plan), plan.bytes() - 7);
    }

    /// Without the settings nobody knows where models go: gigabytes would
    /// come to the wrong disk.
    #[test]
    fn nothing_is_downloaded_without_the_settings() {
        let srv = hub::MockHub::start();
        srv.add("org/one-GGUF", "one-Q4_K_M.gguf", &model("llama", 4, 10));
        let hub = Hub::at(&srv.base, None).expect("hub");
        let hw = Accelerators {
            memory_total: 64 << 30,
            memory_available: 64 << 30,
            ..Default::default()
        };
        let r = ModelRef::parse("org/one-GGUF", None).expect("a name");
        let plan = catalog::look(&hub, &r, &hw, false, Context::Auto);
        let plan = Arc::new(runtime().expect("rt").block_on(plan).expect("a plan"));
        let dir = tempfile::tempdir().expect("tempdir");
        let l = live(dir.path());
        std::fs::write(&l.config_file, "models = [").expect("write");
        let e = l.download(&plan).expect_err("no settings");
        assert!(e.contains("Your settings have an error"), "{e}");
        assert!(l.downloads.now().is_none());
    }

    #[test]
    fn a_computer_in_words() {
        let mut hw = Accelerators {
            memory_total: 16 << 30,
            memory_available: 10 << 30,
            ..Default::default()
        };
        assert_eq!(
            has(&hw, false),
            "This computer has 16 GB of memory, 10 GB of it free, and no graphics card that models can use."
        );
        hw.unified_memory = true;
        assert!(has(&hw, true).ends_with("which its graphics share."));
        let (any, words) = good_for(&hw, false);
        assert!(any > 1_000_000_000 && words.contains("slowly"), "{words}");
    }
}
