// SPDX-License-Identifier: GPL-3.0-or-later
//! Models by name: what `termos model pull` fetches, what is in the cache,
//! and the ids the router serves them under (D-066).
//!
//! A model is named `REPO` or `REPO:SELECTOR`, where the selector is a
//! quantization (`q4_k_m`) or a file path (`tinyllamas/stories260K.gguf`).
//! - GGUF repositories: one file (with its parts, when split) is chosen,
//!   by the selector or by what fits this machine best; llama.cpp runs it.
//! - Other repositories with `config.json` and safetensors weights: the
//!   files a BERT-family embedding model needs; candle runs it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::SystemTime;

use serde_json::Value;
use termos_core::config::models::{Context, ServerConfig};
use termos_hw::accel::Accelerators;

use crate::cache::{Cache, CachedRepo};
use crate::fit::{self, Choice, Estimate, Shape};
use crate::gguf;
use crate::hub::{Hub, HubError, RepoFile, valid_repo};
use crate::shape;

/// `REPO[:SELECTOR]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelRef {
    pub repo: String,
    pub selector: Option<String>,
    pub revision: String,
}

impl ModelRef {
    pub fn parse(s: &str, revision: Option<&str>) -> Result<Self, String> {
        let (repo, selector) = match s.split_once(':') {
            Some((r, sel)) if !sel.is_empty() => (r, Some(sel.to_owned())),
            Some((r, _)) => (r, None),
            None => (s, None),
        };
        if !valid_repo(repo) {
            return Err(format!(
                "`{repo}` is not a Hugging Face repository (like org/name)"
            ));
        }
        Ok(Self {
            repo: repo.to_owned(),
            selector,
            revision: revision.unwrap_or("main").to_owned(),
        })
    }
}

/// What a model is, for the backends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    /// A GGUF file (the first part, when split) for llama.cpp.
    Gguf { file: String },
    /// A BERT-family embedding model (safetensors) for candle.
    Embedding,
    /// Served by a configured server (`[models.servers]`).
    Server { name: String },
}

/// A downloaded model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalModel {
    /// What clients call it (`/v1/models`).
    pub id: String,
    pub repo: String,
    pub commit: String,
    /// The snapshot folder.
    pub dir: PathBuf,
    pub kind: Kind,
    /// Bytes of weights.
    pub size: u64,
    /// Parts of a split file that are not there (a download that was broken
    /// off): it cannot run.
    pub missing: u32,
}

impl LocalModel {
    /// The GGUF file's path, for llama.cpp.
    pub fn gguf_path(&self) -> Option<PathBuf> {
        match &self.kind {
            Kind::Gguf { file } => Some(self.dir.join(file)),
            _ => None,
        }
    }

    /// The GGUF file's header (remembered, see [`header`]).
    pub fn header(&self) -> Option<Arc<gguf::Header>> {
        self.gguf_path().and_then(|p| header(&p))
    }

    /// What its memory depends on, when a file says so.
    pub fn shape(&self) -> Option<Shape> {
        match &self.kind {
            Kind::Gguf { .. } => self.header()?.shape(),
            Kind::Embedding => None,
            Kind::Server { .. } => read_config(&self.dir).as_ref().and_then(shape::of_config),
        }
    }

    /// What is missing of it, and how to get it: by its file, as the
    /// repository alone could name another one.
    pub fn incomplete(&self) -> Option<String> {
        let Kind::Gguf { file } = &self.kind else {
            return None;
        };
        let what = match self.missing {
            0 => return None,
            1 => "a part is missing".to_owned(),
            n => format!("{n} parts are missing"),
        };
        Some(format!(
            "not complete, {what}: `termos model pull {}:{file}` fetches the rest",
            self.repo
        ))
    }

    /// Whether it answers a chat: not a model for embeddings, not a file
    /// that belongs to another model, not one with parts missing. What a
    /// configured server runs is for its owner to know.
    pub fn is_chat(&self) -> bool {
        match &self.kind {
            Kind::Gguf { .. } => self.missing == 0 && self.header().is_some_and(|h| h.is_chat()),
            Kind::Embedding => false,
            Kind::Server { .. } => true,
        }
    }
}

/// A snapshot's `config.json`.
fn read_config(dir: &Path) -> Option<Value> {
    use std::io::Read as _;
    let mut text = Vec::new();
    // It comes from the network: a few KiB, not whatever is there.
    let file = std::fs::File::open(dir.join("config.json")).ok()?;
    file.take(4 << 20).read_to_end(&mut text).ok()?;
    serde_json::from_slice(&text).ok()
}

type Headers = BTreeMap<PathBuf, (u64, SystemTime, Option<Arc<gguf::Header>>)>;

/// The headers read so far. A header is several MiB of vocabulary, and the
/// list of models is asked for often.
static HEADERS: LazyLock<Mutex<Headers>> = LazyLock::new(Mutex::default);

/// A local GGUF file's header, read once until the file changes.
pub fn header(path: &Path) -> Option<Arc<gguf::Header>> {
    let meta = std::fs::metadata(path).ok()?;
    let stamp = (
        meta.len(),
        meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
    );
    if let Ok(known) = HEADERS.lock()
        && let Some((len, time, h)) = known.get(path)
        && (*len, *time) == stamp
    {
        return h.clone();
    }
    let h = local_header(path).map(Arc::new);
    if let Ok(mut known) = HEADERS.lock() {
        // Nobody has this many models; a list that only grows would be a leak.
        if known.len() >= 256 {
            known.clear();
        }
        known.insert(path.to_owned(), (stamp.0, stamp.1, h.clone()));
    }
    h
}

/// A GGUF file that is not a model on its own: a later part of a split
/// file, or one that belongs to a model, by the names llama.cpp gives them.
/// Those are small, so each would fit where its model does not.
fn secondary_gguf(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    // How often each weight was used, for who quantizes the model.
    let stem = name.strip_suffix(".gguf").unwrap_or(&name);
    if stem.starts_with("imatrix") || stem.ends_with("imatrix") {
        return true;
    }
    // What sees or hears for it, and what drafts its answers.
    if name.contains("mmproj")
        || ["mtp-", "dflash-", "eagle3-", "dspark-"]
            .iter()
            .any(|kind| name.starts_with(kind))
    {
        return true;
    }
    split_part(&name).is_some_and(|(n, _)| n != 1)
}

/// `name-00002-of-00005.gguf` → (2, 5).
fn split_part(name: &str) -> Option<(u32, u32)> {
    let stem = name.strip_suffix(".gguf")?;
    let (head, total) = stem.rsplit_once("-of-")?;
    let (_, part) = head.rsplit_once('-')?;
    if part.len() == 5 && total.len() == 5 {
        Some((part.parse().ok()?, total.parse().ok()?))
    } else {
        None
    }
}

/// The parts of a split GGUF file (or just the file).
pub fn parts_of<'a>(first: &str, files: &'a [RepoFile]) -> Vec<&'a RepoFile> {
    let lower = first.to_ascii_lowercase();
    match split_part(&lower) {
        Some((_, total)) => {
            let prefix = &first[..first.len() - "-00001-of-00000.gguf".len()];
            files
                .iter()
                .filter(|f| {
                    f.path.starts_with(prefix)
                        && split_part(&f.path.to_ascii_lowercase()).is_some_and(|(_, t)| t == total)
                })
                .collect()
        }
        None => files.iter().filter(|f| f.path == first).collect(),
    }
}

/// Files an embedding model needs.
const EMBEDDING_FILES: &[&str] = &[
    "config.json",
    "tokenizer.json",
    "tokenizer_config.json",
    "special_tokens_map.json",
    "modules.json",
    "1_Pooling/config.json",
];

/// What a pull will fetch.
#[derive(Debug, Clone)]
pub struct Plan {
    pub repo: String,
    pub revision: String,
    pub commit: String,
    pub files: Vec<RepoFile>,
    pub kind: Kind,
    /// The ranked GGUF choices (empty for other kinds).
    pub choices: Vec<Choice>,
    /// The estimate for what will be fetched.
    pub estimate: Option<Estimate>,
    pub placement: Option<fit::Placement>,
    /// False: its chat template has no tools ([`NO_TOOLS`]).
    pub tools: bool,
    /// False: it answers no chat (embeddings, speech).
    pub chat: bool,
}

/// Said of a model whose chat template has no tools: llama.cpp cannot tell it
/// which there are.
pub const NO_TOOLS: &str = "it was not made to use tools: it can talk, but hardly work with files";

impl Plan {
    pub fn bytes(&self) -> u64 {
        self.files.iter().map(|f| f.size).sum()
    }
}

/// Why a model cannot be planned.
#[derive(Debug, thiserror::Error)]
pub enum PlanError {
    #[error(transparent)]
    Hub(#[from] HubError),
    #[error("{0}")]
    Choice(String),
}

/// Reads a GGUF header from the Hub, fetching more until it is complete.
pub async fn remote_header(
    hub: &Hub,
    repo: &str,
    commit: &str,
    path: &str,
) -> Option<gguf::Header> {
    let mut want: u64 = 1 << 20;
    loop {
        let bytes = hub.head_bytes(repo, commit, path, want).await.ok()?;
        match gguf::parse(&bytes) {
            Ok(h) => return Some(h),
            Err(gguf::GgufError::Incomplete(n))
                if n <= gguf::MAX_HEADER && (bytes.len() as u64) == want =>
            {
                want = n.max(want * 2).min(gguf::MAX_HEADER);
            }
            Err(_) => return None,
        }
    }
}

/// Reads a local GGUF file's header.
pub fn local_header(path: &Path) -> Option<gguf::Header> {
    use std::io::Read as _;
    let mut f = std::fs::File::open(path).ok()?;
    let mut buf = Vec::new();
    let mut want: u64 = 1 << 20;
    loop {
        buf.resize(usize::try_from(want).ok()?, 0);
        let mut n = 0;
        while n < buf.len() {
            match f.read(&mut buf[n..]) {
                Ok(0) => break,
                Ok(k) => n += k,
                Err(_) => return None,
            }
        }
        match gguf::parse(&buf[..n]) {
            Ok(h) => return Some(h),
            Err(gguf::GgufError::Incomplete(k)) if (n as u64) == want && k <= gguf::MAX_HEADER => {
                want = k.max(want * 2).min(gguf::MAX_HEADER);
                f = std::fs::File::open(path).ok()?;
            }
            Err(_) => return None,
        }
    }
}

/// Whether a `config.json` is a BERT-family model candle can embed with.
pub fn is_bert(v: &Value) -> bool {
    let arch_ok = v
        .get("architectures")
        .and_then(Value::as_array)
        .is_some_and(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .any(|s| s.starts_with("Bert"))
        });
    arch_ok || v.get("model_type").and_then(Value::as_str) == Some("bert")
}

/// Plans a pull: the commit, the files, and how they will fit.
pub async fn plan(
    hub: &Hub,
    r: &ModelRef,
    hw: &Accelerators,
    gpu: bool,
    context: Context,
) -> Result<Plan, PlanError> {
    let plan = look(hub, r, hw, gpu, context).await?;
    if r.selector.is_none()
        && !plan.choices.is_empty()
        && plan.placement == Some(fit::Placement::TooBig)
    {
        return Err(PlanError::Choice(format!(
            "none of {}'s files fits this machine: pick one with {}:<quant> to fetch it anyway",
            r.repo, r.repo
        )));
    }
    Ok(plan)
}

/// The same for who only looks: where no file fits, the smallest is named.
pub async fn look(
    hub: &Hub,
    r: &ModelRef,
    hw: &Accelerators,
    gpu: bool,
    context: Context,
) -> Result<Plan, PlanError> {
    let commit = hub.commit(&r.repo, &r.revision).await?;
    let all = hub.files(&r.repo, &commit).await?;
    let ggufs: Vec<&RepoFile> = all
        .iter()
        .filter(|f| f.path.to_ascii_lowercase().ends_with(".gguf") && !secondary_gguf(&f.path))
        .collect();
    if !ggufs.is_empty() {
        // Each candidate's size includes its other parts.
        let sized: Vec<(String, u64)> = ggufs
            .iter()
            .map(|f| {
                (
                    f.path.clone(),
                    parts_of(&f.path, &all).iter().map(|p| p.size).sum(),
                )
            })
            .collect();
        let chosen: Option<String> = match &r.selector {
            Some(sel) => {
                let s = sel.to_ascii_lowercase();
                let exact = sized.iter().find(|(p, _)| p.to_ascii_lowercase() == s);
                let by_quant = sized.iter().find(|(p, _)| {
                    fit::quant_label(p).is_some_and(|q| q.to_ascii_lowercase() == s)
                });
                let by_name = sized
                    .iter()
                    .find(|(p, _)| p.to_ascii_lowercase().contains(&s));
                match exact.or(by_quant).or(by_name) {
                    Some((p, _)) => Some(p.clone()),
                    None => {
                        let names: Vec<&str> = sized.iter().map(|(p, _)| p.as_str()).collect();
                        return Err(PlanError::Choice(format!(
                            "{} has no GGUF file matching `{sel}`; it has: {}",
                            r.repo,
                            names.join(", ")
                        )));
                    }
                }
            }
            None => None,
        };
        // The shape, from one file's header (the files share it).
        let probe = chosen.clone().unwrap_or_else(|| sized[0].0.clone());
        let header = remote_header(hub, &r.repo, &commit, &probe).await;
        let shape = header.as_ref().and_then(gguf::Header::shape);
        let choices = fit::rank(&sized, shape.as_ref(), context, hw, gpu);
        let pick = match chosen {
            Some(p) => p,
            None => {
                let best = choices.first();
                let best = match best.filter(|c| c.placement != fit::Placement::TooBig) {
                    Some(c) => Some(c),
                    None => choices.iter().min_by_key(|c| c.estimate.files()),
                };
                best.map(|c| c.file.clone()).unwrap_or(probe)
            }
        };
        let choice = choices.iter().find(|c| c.file == pick).cloned();
        let files: Vec<RepoFile> = parts_of(&pick, &all).into_iter().cloned().collect();
        return Ok(Plan {
            repo: r.repo.clone(),
            revision: r.revision.clone(),
            commit,
            estimate: choice.as_ref().map(|c| c.estimate),
            placement: choice.as_ref().map(|c| c.placement),
            files,
            kind: Kind::Gguf { file: pick },
            choices,
            chat: header.as_ref().is_none_or(gguf::Header::is_chat),
            tools: header.is_none_or(|h| h.has_tools()),
        });
    }
    // Safetensors: an embedding model.
    let has = |p: &str| all.iter().any(|f| f.path == p);
    if has("config.json") && all.iter().any(|f| f.path.ends_with(".safetensors")) {
        let mut files: Vec<RepoFile> = all
            .iter()
            .filter(|f| {
                EMBEDDING_FILES.contains(&f.path.as_str())
                    || (f.path.ends_with(".safetensors") && !f.path.contains('/'))
                    || f.path == "model.safetensors.index.json"
            })
            .cloned()
            .collect();
        files.sort_by(|a, b| a.path.cmp(&b.path));
        let weights: u64 = files
            .iter()
            .filter(|f| f.path.ends_with(".safetensors"))
            .map(|f| f.size)
            .sum();
        let estimate = Estimate::weights_only(weights);
        return Ok(Plan {
            repo: r.repo.clone(),
            revision: r.revision.clone(),
            commit,
            placement: Some(fit::place(&estimate, hw, false)),
            estimate: Some(estimate),
            files,
            kind: Kind::Embedding,
            choices: Vec::new(),
            tools: false,
            chat: false,
        });
    }
    Err(PlanError::Choice(format!(
        "{} has neither GGUF files nor safetensors weights with a config.json",
        r.repo
    )))
}

/// Every runnable model in the cache, with its id.
pub fn scan(cache: &Cache, servers: &BTreeMap<String, ServerConfig>) -> Vec<LocalModel> {
    let mut out = Vec::new();
    for CachedRepo {
        repo, snapshots, ..
    } in cache.repos()
    {
        // The most recently used snapshot of each repository.
        let Some(s) = snapshots.first() else { continue };
        let server = servers
            .iter()
            .find(|(_, c)| c.models.iter().any(|m| m == &repo))
            .map(|(n, _)| n.clone());
        if let Some(name) = server {
            out.push(LocalModel {
                id: repo.clone(),
                repo: repo.clone(),
                commit: s.commit.clone(),
                dir: s.dir.clone(),
                kind: Kind::Server { name },
                size: s.size(),
                missing: 0,
            });
            continue;
        }
        let ggufs: Vec<&(u64, String)> = s
            .files
            .iter()
            .filter(|(_, p)| p.to_ascii_lowercase().ends_with(".gguf") && !secondary_gguf(p))
            .collect();
        if !ggufs.is_empty() {
            let many = ggufs.len() > 1;
            for (size, path) in ggufs {
                let id = if many {
                    format!(
                        "{repo}:{}",
                        fit::quant_label(path)
                            .map_or_else(|| path.clone(), |q| q.to_ascii_lowercase())
                    )
                } else {
                    repo.clone()
                };
                let (total, missing) = match split_part(&path.to_ascii_lowercase()) {
                    Some((_, of)) => {
                        let prefix = &path[..path.len() - "-00001-of-00000.gguf".len()];
                        let parts: BTreeMap<u32, u64> = s
                            .files
                            .iter()
                            .filter(|(_, p)| p.starts_with(prefix))
                            .filter_map(|(size, p)| {
                                let (n, all) = split_part(&p.to_ascii_lowercase())?;
                                (all == of && (1..=of).contains(&n)).then_some((n, *size))
                            })
                            .collect();
                        let there = u32::try_from(parts.len()).unwrap_or(u32::MAX);
                        (parts.values().sum(), of.saturating_sub(there))
                    }
                    None => (*size, 0),
                };
                out.push(LocalModel {
                    id,
                    repo: repo.clone(),
                    commit: s.commit.clone(),
                    dir: s.dir.clone(),
                    kind: Kind::Gguf { file: path.clone() },
                    size: total,
                    missing,
                });
            }
            continue;
        }
        let config = read_config(&s.dir);
        if config.as_ref().is_some_and(is_bert) && s.dir.join("tokenizer.json").exists() {
            out.push(LocalModel {
                id: repo.clone(),
                repo: repo.clone(),
                commit: s.commit.clone(),
                dir: s.dir.clone(),
                kind: Kind::Embedding,
                size: s.size(),
                missing: 0,
            });
        }
    }
    out
}

/// The ids of the downloaded models that answer a chat.
pub fn chats(cache: &Cache, servers: &BTreeMap<String, ServerConfig>) -> Vec<String> {
    scan(cache, servers)
        .into_iter()
        .filter(LocalModel::is_chat)
        .map(|m| m.id)
        .collect()
}

/// Finds a model by id, or by repository when it has one model.
pub fn find<'a>(models: &'a [LocalModel], id: &str) -> Option<&'a LocalModel> {
    models.iter().find(|m| m.id == id).or_else(|| {
        let mut same = models.iter().filter(|m| m.repo == id);
        let first = same.next()?;
        same.next().is_none().then_some(first)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn references_and_split_files() {
        let r = ModelRef::parse("Qwen/Qwen2.5-0.5B-Instruct-GGUF:q4_k_m", None).expect("ref");
        assert_eq!(
            (r.repo.as_str(), r.selector.as_deref(), r.revision.as_str()),
            ("Qwen/Qwen2.5-0.5B-Instruct-GGUF", Some("q4_k_m"), "main")
        );
        let r = ModelRef::parse("ggml-org/models:tinyllamas/stories260K.gguf", Some("v1"))
            .expect("ref");
        assert_eq!(r.selector.as_deref(), Some("tinyllamas/stories260K.gguf"));
        assert!(ModelRef::parse("../x", None).is_err());
        assert_eq!(split_part("m-q8_0-00002-of-00003.gguf"), Some((2, 3)));
        assert!(secondary_gguf("m-Q8_0-00002-of-00003.gguf"));
        assert!(!secondary_gguf("m-Q8_0-00001-of-00003.gguf"));
        for part in [
            "mmproj-model-f16.gguf",
            "MTP/mtp-Model-27B-Q4_0.gguf",
            "dflash-Model-30B-Q8_0.gguf",
            "Model-35B-imatrix.gguf",
            "imatrix_unsloth.gguf",
        ] {
            assert!(secondary_gguf(part), "{part}");
        }
        // These are the models themselves.
        for model in [
            "Model-9B-NEO-IMATRIX-MAX-MTP-Q4_K_M.gguf",
            "Model-27B-iMatrix-MTP.gguf",
        ] {
            assert!(!secondary_gguf(model), "{model}");
        }
        let f = |p: &str| RepoFile {
            path: p.into(),
            size: 1,
            sha256: None,
            git_oid: String::new(),
        };
        let files = vec![
            f("m-Q8_0-00001-of-00002.gguf"),
            f("m-Q8_0-00002-of-00002.gguf"),
            f("m-Q4_0.gguf"),
        ];
        assert_eq!(parts_of("m-Q8_0-00001-of-00002.gguf", &files).len(), 2);
        assert_eq!(parts_of("m-Q4_0.gguf", &files).len(), 1);
    }

    #[test]
    fn embedding_models() {
        let qwen = serde_json::json!({"architectures": ["Qwen2ForCausalLM"]});
        assert!(!is_bert(&qwen));
        assert!(is_bert(
            &serde_json::json!({"architectures": ["BertModel"]})
        ));
        assert!(is_bert(&serde_json::json!({"model_type": "bert"})));
    }

    /// Puts a file into a cache as a pull would.
    fn put(cache: &Cache, repo: &str, path: &str, content: &[u8]) {
        let file = cache.snapshot_dir(repo, &"a".repeat(40)).join(path);
        std::fs::create_dir_all(file.parent().expect("dir")).expect("mkdir");
        std::fs::write(file, content).expect("write");
    }

    #[test]
    fn chat_models_and_what_is_none() {
        use crate::gguf::{Value as G, build};
        let dir = tempfile::tempdir().expect("tempdir");
        let cache = Cache::new(dir.path().to_owned());
        let file = |arch: &str, more: &[(&str, G)]| {
            let mut keys = vec![("general.architecture", G::Str(arch.into()))];
            keys.extend(more.iter().cloned());
            build(&keys, 0)
        };
        let chat = file("llama", &[]);
        put(&cache, "org/chat", "chat-Q4_0.gguf", &chat);
        put(&cache, "org/seeing", "seeing-Q4_0.gguf", &chat);
        put(
            &cache,
            "org/seeing",
            "mmproj-seeing-f16.gguf",
            &file("clip", &[]),
        );
        // Two of three parts are there; all of the next.
        put(&cache, "org/cut", "cut-00001-of-00003.gguf", &chat);
        put(&cache, "org/cut", "cut-00003-of-00003.gguf", b"xx");
        put(&cache, "org/split", "split-00001-of-00002.gguf", &chat);
        put(&cache, "org/split", "split-00002-of-00002.gguf", b"xx");
        for (repo, bytes) in [
            ("org/bert", file("nomic-bert", &[])),
            (
                "org/embed",
                file("qwen3", &[("qwen3.pooling_type", G::U64(3))]),
            ),
            ("org/projector", file("clip", &[])),
            (
                "org/adapter",
                file("llama", &[("general.type", G::Str("adapter".into()))]),
            ),
            (
                "org/reads-both-ways",
                file("lfm2", &[("lfm2.attention.causal", G::Bool(false))]),
            ),
            ("org/damaged", b"GGUF".to_vec()),
        ] {
            put(&cache, repo, "model.gguf", &bytes);
        }
        let models = scan(&cache, &BTreeMap::new());
        assert_eq!(models.len(), 10);
        let chats: Vec<&str> = models
            .iter()
            .filter(|m| m.is_chat())
            .map(|m| m.id.as_str())
            .collect();
        assert_eq!(chats, ["org/chat", "org/seeing", "org/split"]);
        let missing: Vec<(&str, u32)> = models
            .iter()
            .filter(|m| m.missing > 0)
            .map(|m| (m.id.as_str(), m.missing))
            .collect();
        assert_eq!(missing, [("org/cut", 1)]);
    }

    #[test]
    fn a_header_is_read_again_when_its_file_changed() {
        use crate::gguf::{Value as G, build};
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("m.gguf");
        let name = || header(&path).and_then(|h| h.name().map(str::to_owned));
        assert_eq!(name(), None);
        std::fs::write(&path, build(&[("general.name", G::Str("one".into()))], 0)).expect("write");
        assert_eq!(name().as_deref(), Some("one"));
        std::fs::write(&path, build(&[("general.name", G::Str("three".into()))], 0))
            .expect("write");
        assert_eq!(name().as_deref(), Some("three"));
    }
}
