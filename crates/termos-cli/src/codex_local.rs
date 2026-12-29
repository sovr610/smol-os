// SPDX-License-Identifier: GPL-3.0-or-later
//! `termos agent external codex --local [MODEL]`: Codex CLI on a model on this
//! computer, without an account and without the user's own Codex settings
//! (D-160; `termos_devkit::codex_local` for its folder and options,
//! `termos_models::relay` for how it finds the router).
//!
//! TermOS's windows name the model in the place of the account:
//! `--account local:org/model`.

use std::io::IsTerminal as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context as _, bail};
use secrecy::SecretString;
use termos_core::agents::local_model;
use termos_core::config::Config;
use termos_core::config::models::{AGENT_CONTEXT, tokens};
use termos_core::paths::Paths;
use termos_devkit::accounts::{Account, Accounts, DEFAULT, credential_variables, default_home};
use termos_devkit::cli_agents::{self as ca, Tool};
use termos_devkit::codex_local::{self as folder, KEY_VARIABLE, Local};
use termos_models::relay::{self, There, Upstream};

use crate::coding_agents::{Resolved, describe, env, home};
use crate::shim::Launch;

/// Tells the hooks which model a window has: they report it as its account.
pub(crate) const MODEL_VARIABLE: &str = "TERMOS_LOCAL_MODEL";

/// A server that does not say how long its context is.
const USUAL_CONTEXT: u64 = 32_768;

/// That Codex is to run on a model on this computer.
pub(crate) struct Asked<'a> {
    /// Empty: not named.
    pub(crate) model: &'a str,
    /// What Codex gets besides.
    pub(crate) args: &'a [String],
    /// A window of TermOS's asks, which closes with this process.
    pub(crate) window: bool,
}

/// Whether the preset `name`, which runs `program`, is asked for on a model on
/// this computer. `is_here`: the model of that name is here.
pub(crate) fn asked<'a>(
    name: &str,
    program: &str,
    account: Option<&'a str>,
    args: &'a [String],
    is_here: &dyn Fn(&str) -> bool,
) -> anyhow::Result<Option<Asked<'a>>> {
    // The user can have put a program of their own there, by its path.
    let tool = Tool::from_name(program).or_else(|| Tool::from_name(name));
    let asked = if let Some(model) = account.and_then(local_model) {
        Asked {
            model,
            args,
            window: true,
        }
    } else {
        // Another program than these may have such an option itself.
        let Some((first, rest)) = args.split_first().filter(|_| tool.is_some()) else {
            return Ok(None);
        };
        let (model, args) = match (first.strip_prefix("--local"), rest) {
            (Some(""), [m, more @ ..]) if is_a_name(m) || is_here(m) => (m.as_str(), more),
            (Some(""), _) => ("", rest),
            (Some(m), _) if m.starts_with('=') => (&m[1..], rest),
            _ => return Ok(None),
        };
        Asked {
            model,
            args,
            window: false,
        }
    };
    if tool != Some(Tool::Codex) {
        bail!("only Codex CLI runs on a local model");
    }
    Ok(Some(asked))
}

/// Whether a word looks like a model's name, its owner's before a slash, and
/// not like a message for Codex.
fn is_a_name(word: &str) -> bool {
    word.contains('/') && !word.starts_with(['-', '/', '.']) && !word.contains(char::is_whitespace)
}

/// How to run Codex on the model, and the options before all others.
pub(crate) struct Ready {
    pub(crate) launch: Launch,
    pub(crate) options: Vec<String>,
    /// Where the model answers.
    pub(crate) url: String,
}

/// `sandbox = true` and `network = false`: Codex has no network at all then,
/// and would ask a model that it cannot reach again and again.
pub(crate) const CUT_OFF: &str = "Codex reaches the model on this computer over the network, and [agents.external.codex] has `network = false`. Write `network = \"ask\"` there: then it reaches the model, and where you let it go.";

/// Gets everything ready. `None`: it cannot be, and the user has been told.
pub(crate) fn open(
    paths: &Paths,
    config: &Config,
    config_file: &Path,
    asked: &Asked<'_>,
) -> anyhow::Result<Option<Ready>> {
    match ready(paths, config, config_file, asked) {
        Ok(ready) => Ok(ready),
        Err(why) => {
            eprintln!("termos: {why:#}");
            if asked.window && std::io::stdin().is_terminal() {
                // The window goes with this process.
                eprintln!("\n[press Enter to close]");
                let _ = std::io::stdin().read_line(&mut String::new());
            }
            Ok(None)
        }
    }
}

fn ready(
    paths: &Paths,
    config: &Config,
    config_file: &Path,
    asked: &Asked<'_>,
) -> anyhow::Result<Option<Ready>> {
    let ids = crate::local_provider::models(config);
    let id = choose(&ids, asked.model)?;
    let resolved =
        crate::coding_agents::resolve_external(paths, config, Tool::Codex.name(), Some(DEFAULT))?;
    let launch = match resolved {
        Resolved::Launch(launch) => *launch,
        Resolved::NotHere => return Ok(None),
        Resolved::AsItIs => bail!("Codex CLI is not installed: `termos agent install codex`"),
    };
    let version = crate::shim::codex_version(&paths.data_dir, &launch.program);
    if !version.is_some_and(|v| ca::at_least(&v, folder::LEAST)) {
        bail!("this needs Codex 0.180 or newer: `termos agent update codex`");
    }

    let find = finder(paths, config_file);
    let runtime = crate::runtime()?;
    let there = runtime.block_on(async {
        let (url, token) = find().await?;
        relay::models(&url, &token).await
    });
    let there = there.map_err(anyhow::Error::msg)?;
    let context = suits(&there, id)?;

    let dir = home();
    let theirs = default_home(Tool::Codex, &env, dir.as_deref());
    let (account, new) = folder::prepare(&paths.data_dir, theirs.as_deref())
        .context("cannot make a folder for Codex")?;
    register(config, &launch.program, &account, new);
    // The others too: its `/model` shows what is in the catalog.
    let models: Vec<Local> = there.iter().filter_map(for_codex).collect();
    let catalog = folder::write_catalog(&paths.data_dir, &models)
        .context("cannot write Codex's list of models")?;

    let key = termos_models::router::token().map_err(anyhow::Error::msg)?;
    let url = listen(key.clone(), find)?;
    // Not among what Codex prints: `codex exec --json` is for programs.
    eprintln!(
        "termos: Codex on {id}, on this computer: {} of context, no account. Without a graphics \
         card the first answer takes minutes; TermOS's own agent begins sooner.",
        tokens(context)
    );
    Ok(Some(Ready {
        options: folder::options(&format!("{url}/v1"), id, &catalog, asked.args),
        launch: on_the_model(launch, account, id, key, &env),
        url,
    }))
}

/// The model `wanted` names; the only one when it names none.
fn choose<'a>(ids: &'a [String], wanted: &str) -> anyhow::Result<&'a str> {
    if !wanted.is_empty() {
        // Without the file's name, where there is one file.
        let of = |id: &&String| {
            let repo = id.strip_prefix(wanted);
            repo.is_some_and(|rest| rest.is_empty() || rest.starts_with(':'))
        };
        let mut found = ids.iter().filter(of);
        return match (found.next(), found.next()) {
            (Some(id), None) => Ok(id),
            (Some(_), Some(_)) => Err(which(ids.iter().filter(of))),
            _ => bail!(
                "there is no model {wanted} on this computer: `termos model pull {wanted}` fetches \
                 it, `termos model list` shows what there is"
            ),
        };
    }
    match ids {
        [] => bail!(
            "there is no model on this computer yet. “Get started” in the TermOS menu (AI agents) \
             finds one that fits, or `termos model recommend`."
        ),
        [one] => Ok(one),
        _ => Err(which(ids.iter())),
    }
}

fn which<'a>(ids: impl Iterator<Item = &'a String>) -> anyhow::Error {
    let odd = |c: char| !c.is_ascii_alphanumeric() && !"/:._-".contains(c);
    let word = |id: &String| match id {
        // For a shell to take it as one word.
        id if id.contains('"') => format!("'{id}'"),
        id if id.contains(odd) => format!("\"{id}\""),
        id => id.clone(),
    };
    let lines: Vec<String> = ids
        .map(|id| format!("  termos agent external codex --local {}", word(id)))
        .collect();
    anyhow::anyhow!("which model?\n{}", lines.join("\n"))
}

/// The context of the model `id`, when Codex can work with it.
fn suits(there: &[There], id: &str) -> anyhow::Result<u64> {
    let Some(m) = there.iter().find(|m| m.id == id) else {
        bail!("{id} cannot answer now: `termos models status` says more");
    };
    if !m.tools {
        bail!(
            "{id} was not made to use tools, and Codex works with nothing else. Take another model."
        );
    }
    let context = m.context.unwrap_or(USUAL_CONTEXT);
    if context < AGENT_CONTEXT {
        let note = m.note.as_deref().unwrap_or_default();
        let note = if note.is_empty() {
            String::new()
        } else {
            format!(" {note}.")
        };
        bail!(
            "{id} would get {} of context here. Codex needs {}, better 32K.{note} TermOS's own \
             agent makes do with less.",
            tokens(context),
            tokens(AGENT_CONTEXT)
        );
    }
    Ok(context)
}

fn for_codex(m: &There) -> Option<Local> {
    let context = m.context.unwrap_or(USUAL_CONTEXT);
    (m.tools && context >= AGENT_CONTEXT).then(|| Local {
        id: m.id.clone(),
        context,
    })
}

/// Finds the router, and starts one where there is none.
fn finder(paths: &Paths, config_file: &Path) -> Upstream {
    let paths = paths.clone();
    let config_file = config_file.to_owned();
    let termos = std::env::current_exe().ok();
    Arc::new(move || {
        let (paths, config_file, termos): (Paths, PathBuf, _) =
            (paths.clone(), config_file.clone(), termos.clone());
        Box::pin(async move {
            termos_ai::provider::local::router(&paths, termos.as_deref(), Some(&config_file))
                .await
                .map_err(|e| e.message)
        })
    })
}

/// Answers Codex at an address of this window's own, as long as this process
/// lives; the address.
fn listen(key: SecretString, find: Upstream) -> anyhow::Result<String> {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0))
        .and_then(|l| l.set_nonblocking(true).map(|()| l))
        .context("cannot listen on this computer's own address")?;
    let url = format!("http://{}", listener.local_addr()?);
    let runtime = crate::runtime()?;
    std::thread::Builder::new()
        .name("codex-relay".into())
        .spawn(move || {
            runtime.block_on(async {
                match tokio::net::TcpListener::from_std(listener) {
                    Ok(l) => relay::serve(l, key, find).await,
                    Err(e) => tracing::warn!("Codex's address does not answer: {e}"),
                }
            });
        })
        .context("cannot start a thread")?;
    Ok(url)
}

/// TermOS's MCP server in the folder's settings, as in those of an account,
/// but only once: who takes it out wants it out. The hooks follow with those of
/// every window (`agent_hooks::ensure`).
fn register(config: &Config, program: &Path, account: &Account, new: bool) {
    if new
        && config.agents.termos_mcp.register
        && let Err(e) = crate::coding_agents::register_tool(program, account)
    {
        eprintln!(
            "termos: could not register TermOS's MCP server with {}: {e:#}",
            describe(account)
        );
    }
}

/// `launch` with the environment of a window on the model `id`.
fn on_the_model(
    mut launch: Launch,
    account: Account,
    id: &str,
    key: SecretString,
    get: &dyn Fn(&str) -> Option<String>,
) -> Launch {
    let pin = crate::shim::pin_variable(Tool::Codex);
    launch.env.retain(|(k, _)| *k != pin);
    launch.env.extend(account.env());
    launch.env.push((MODEL_VARIABLE.to_owned(), id.to_owned()));
    launch.env.extend(not_through_a_proxy(get));
    // No account is asked, so nothing of one goes along.
    launch.unset = credential_variables(Tool::Codex)
        .iter()
        .map(|v| (*v).to_owned())
        .collect();
    launch.unset.push(pin);
    launch.secrets.set(KEY_VARIABLE, key);
    launch.account = Some(account);
    launch
}

/// A proxy that the environment names would get the user's words and code, and
/// look for the model on its own machine.
fn not_through_a_proxy(get: &dyn Fn(&str) -> Option<String>) -> Vec<(String, String)> {
    let names = ["NO_PROXY", "no_proxy"];
    let had = names.map(|n| get(n).filter(|v| !v.trim().is_empty()));
    let any = had.iter().flatten().next().cloned();
    let with = |had: Option<String>| match had.or_else(|| any.clone()) {
        Some(v) if v.trim() == "*" => v,
        Some(v) => format!("{},127.0.0.1", v.trim_end_matches([',', ' '])),
        None => "127.0.0.1".to_owned(),
    };
    names
        .into_iter()
        .zip(had)
        .map(|(n, v)| (n.to_owned(), with(v)))
        .collect()
}

/// Every account of `tool`, and Codex's folder for local models, for what is
/// done to the settings of all of them.
pub(crate) fn every(paths: &Paths, all: &Accounts, tool: Tool) -> Vec<Account> {
    let mut list = all.list(tool);
    let local = folder::account(&paths.data_dir);
    if tool == Tool::Codex && local.dir.as_ref().is_some_and(|d| d.is_dir()) {
        list.push(local);
    }
    list
}

/// Whether a conversation that `--resume-from` names could go on: none does
/// from an account to a local model, or back.
pub(crate) const NOT_FROM_THERE: &str =
    "a conversation with an account does not go on on a local model, nor the other way round";

#[cfg(test)]
mod tests {
    use super::*;

    fn words(all: &[&str]) -> Vec<String> {
        all.iter().map(|w| (*w).to_owned()).collect()
    }

    #[test]
    fn what_is_asked_for() {
        let of = |program: &str, account: Option<&str>, args: &[&str]| {
            let args = words(args);
            let here = |m: &str| ["plain", "org/m:My file.gguf"].contains(&m);
            let a = asked(program, program, account, &args, &here);
            a.map(|a| a.map(|a| (a.model.to_owned(), a.args.to_vec(), a.window)))
                .map_err(|e| e.to_string())
        };
        let some =
            |model: &str, args: &[&str], window| Ok(Some((model.to_owned(), words(args), window)));
        // Codex's own ways stay as they are.
        assert_eq!(of("codex", None, &[]), Ok(None));
        assert_eq!(of("codex", Some("work"), &["fix", "--local"]), Ok(None));
        assert_eq!(of("codex", None, &["--local"]), some("", &[], false));
        assert_eq!(
            of("codex", None, &["--local", "org/m:q4", "exec", "-"]),
            some("org/m:q4", &["exec", "-"], false)
        );
        assert_eq!(
            of("codex", None, &["--local=org/m", "exec"]),
            some("org/m", &["exec"], false)
        );
        assert_eq!(of("codex", None, &["--localhost"]), Ok(None));
        // Old names have no owner, and a file's can have spaces.
        for model in ["plain", "org/m:My file.gguf"] {
            let got = of("codex", None, &["--local", model, "exec"]);
            assert_eq!(got, some(model, &["exec"], false));
        }
        // A message, though it has a slash.
        for said in [
            "look at src/main.rs",
            "/work/notes.md",
            "./notes.md",
            "exec",
        ] {
            let got = of("codex", None, &["--local", said]);
            assert_eq!(got, some("", &[said], false), "{said}");
        }
        assert_eq!(
            of("codex", Some("local:org/m"), &["say hello"]),
            some("org/m", &["say hello"], true)
        );
        assert_eq!(of("codex", Some("local:"), &[]), some("", &[], true));
        let only = Err("only Codex CLI runs on a local model".to_owned());
        assert_eq!(of("claude", None, &["--local"]), only);
        assert_eq!(of("aider", Some("local:org/m"), &[]), only);
        // It may be an option of its own.
        assert_eq!(of("aider", None, &["--local"]), Ok(None));
    }

    #[test]
    fn the_model_is_named_or_the_only_one() {
        let of = |ids: &[&str], wanted: &str| {
            let ids = words(ids);
            let got = choose(&ids, wanted).map(str::to_owned);
            got.map_err(|e| e.to_string())
        };
        assert_eq!(of(&["org/a"], ""), Ok("org/a".into()));
        assert_eq!(of(&["org/a", "org/ab:q4"], "org/a"), Ok("org/a".into()));
        assert_eq!(of(&["org/a:q4", "org/b"], "org/a"), Ok("org/a:q4".into()));
        let two = of(&["org/a:q4", "org/a:q8", "org/b"], "org/a");
        let want = "which model?\n  termos agent external codex --local org/a:q4\n  \
                    termos agent external codex --local org/a:q8";
        assert_eq!(two, Err(want.into()));
        let which = of(&["org/a", "org/b"], "").expect_err("which");
        assert!(which.contains("--local org/a\n") && which.ends_with("--local org/b"));
        let none = of(&[], "").expect_err("none");
        assert!(none.starts_with("there is no model on this computer yet."));
        let gone = of(&["org/a"], "org/c").expect_err("gone");
        assert!(gone.contains("`termos model pull org/c`"), "{gone}");
    }

    #[test]
    fn too_short_or_without_tools_does_not_suit() {
        let model = |context, tools| There {
            id: "org/m".into(),
            context,
            tools,
            note: Some("8K of context is too short for agent work, and why".into()),
        };
        let of = |m: There| suits(&[m], "org/m").map_err(|e| e.to_string());
        assert_eq!(of(model(Some(16_384), true)), Ok(16_384));
        assert_eq!(of(model(None, true)), Ok(32_768), "a server that says none");
        assert_eq!(
            of(model(Some(8_192), true)).expect_err("too short"),
            "org/m would get 8K of context here. Codex needs 16K, better 32K. 8K of context is too \
             short for agent work, and why. TermOS's own agent makes do with less."
        );
        let e = of(model(Some(65_536), false)).expect_err("no tools");
        assert!(e.contains("was not made to use tools"), "{e}");
        assert!(suits(&[], "org/m").is_err());
        // What does not suit is not offered in Codex either.
        assert!(for_codex(&model(Some(8_192), true)).is_none());
        assert!(for_codex(&model(None, false)).is_none());
    }

    #[test]
    fn a_proxy_does_not_get_the_users_words() {
        let of = |upper: Option<&str>, lower: Option<&str>| {
            let get = |k: &str| match k {
                "NO_PROXY" => upper.map(str::to_owned),
                "no_proxy" => lower.map(str::to_owned),
                _ => panic!("{k}"),
            };
            let all = not_through_a_proxy(&get);
            assert_eq!([&all[0].0, &all[1].0], ["NO_PROXY", "no_proxy"]);
            [all[0].1.clone(), all[1].1.clone()]
        };
        assert_eq!(of(None, None), ["127.0.0.1", "127.0.0.1"]);
        // One of them must not hide what the other says.
        let both = "a.example,127.0.0.1";
        assert_eq!(of(Some("a.example,"), None), [both, both]);
        assert_eq!(of(Some(""), Some("a.example")), [both, both]);
        assert_eq!(of(Some("*"), Some("b")), ["*", "b,127.0.0.1"]);
    }
}
