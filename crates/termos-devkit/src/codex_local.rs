// SPDX-License-Identifier: GPL-3.0-or-later
//! Codex CLI on a model on this computer (D-160): its folder, and what it is
//! told at each start.
//!
//! It has a folder of its own, not the user's `~/.codex`: Codex lists the
//! conversations of every provider there and cannot go on with ours, and the
//! descriptions of the user's MCP servers and plugins would fill a small
//! model's context. No account belongs to it, so it is in no list of accounts,
//! and nobody counts what it uses.
//!
//! What changes with each start (the address, the model and its size) is
//! given as options, and in a catalog of models: Codex takes a model it does
//! not know for one with 272,000 tokens of context.

use std::io;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::accounts::{Account, Meta, create_private_dir, link_or_copy};
use crate::cli_agents::{AgentError, Tool, with_its_line_ends};

/// The Codex all this was read from. An older one may not know the options.
pub const LEAST: (u32, u32, u32) = (0, 180, 0);

/// The variable with the key for the window's own address.
pub const KEY_VARIABLE: &str = "TERMOS_CODEX_LOCAL_KEY";

/// What stands in the place of an account's name. No account can be called so.
pub const NAME: &str = "local model";

const CONFIG: &str = include_str!("codex_local/config.toml");
const PROMPT: &str = include_str!("codex_local/prompt.md");

/// The tools of TermOS's MCP server it gets. A small model has to read the
/// description of each before its first word.
const TOOLS: [&str; 5] = [
    "list_panes",
    "read_pane",
    "read_output",
    "run_in_pane",
    "wait_for_pane",
];

/// Its folder. Among those of the accounts, so that agents in the sandbox do
/// not see it either.
pub fn folder(data_dir: &Path) -> PathBuf {
    in_accounts(&data_dir.join("accounts"))
}

pub(crate) fn in_accounts(accounts: &Path) -> PathBuf {
    accounts.join("codex-local").join("home")
}

/// Its folder as that of an account, for all that is done to one.
pub fn account(data_dir: &Path) -> Account {
    Account {
        tool: Tool::Codex,
        name: NAME.to_owned(),
        meta: Meta {
            label: Some("local models".to_owned()),
            ..Meta::default()
        },
        dir: Some(folder(data_dir)),
    }
}

/// Makes the folder ready, and says whether it is new. What is there already
/// is the user's, and stays. `default_home`: the folder they use Codex with;
/// what they tell every agent (`AGENTS.md`) holds here as well.
pub fn prepare(data_dir: &Path, default_home: Option<&Path>) -> io::Result<(Account, bool)> {
    let account = account(data_dir);
    let dir = folder(data_dir);
    if let Some(all) = dir.parent() {
        create_private_dir(all)?;
    }
    create_private_dir(&dir)?;
    let config = dir.join("config.toml");
    let new = !config.exists();
    if new {
        std::fs::write(&config, CONFIG)?;
    }
    let ours = dir.join("AGENTS.md");
    if let Some(theirs) = default_home.map(|d| d.join("AGENTS.md"))
        && theirs.is_file()
        && ours.symlink_metadata().is_err()
    {
        link_or_copy(&theirs, &ours)?;
    }
    Ok((account, new))
}

/// The settings (Codex's `config.toml`) with only the tools of TermOS's MCP
/// server that a small model needs. The user's own list stays.
pub fn with_few_tools(existing: &str) -> Result<String, AgentError> {
    let mut doc: toml_edit::DocumentMut = existing
        .parse()
        .map_err(|e| AgentError::Setup(format!("Codex's config.toml does not parse: {e}")))?;
    let server = doc
        .get_mut("mcp_servers")
        .and_then(|s| s.get_mut("termos"))
        .and_then(toml_edit::Item::as_table_like_mut);
    if let Some(server) = server {
        server
            .entry("enabled_tools")
            .or_insert_with(|| toml_edit::value(toml_edit::Array::from_iter(TOOLS)));
    }
    Ok(with_its_line_ends(existing, &doc))
}

/// A model Codex can choose: its id at the router, and its context in tokens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Local {
    pub id: String,
    pub context: u64,
}

/// Codex's catalog with `models`.
pub fn catalog(models: &[Local]) -> Value {
    let one = |m: &Local| {
        json!({
            "slug": m.id,
            "display_name": m.id,
            "description": "On this computer",
            "context_window": m.context,
            // Codex would wait until 90 % are used. Of 32K that leaves 3K for
            // the model to think and to write the summary.
            "auto_compact_token_limit": m.context / 4 * 3,
            "base_instructions": PROMPT,
            "shell_type": "unified_exec",
            "visibility": "list",
            "supported_in_api": true,
            "priority": 0,
            "truncation_policy": {"mode": "bytes", "limit": 10_000},
            "input_modalities": ["text"],
            "support_verbosity": false,
            "supported_reasoning_levels": [],
            "experimental_supported_tools": [],
        })
    };
    json!({"models": models.iter().map(one).collect::<Vec<_>>()})
}

/// Writes the catalog for the next start, and says where. One that runs has
/// read its own.
pub fn write_catalog(data_dir: &Path, models: &[Local]) -> io::Result<PathBuf> {
    let file = folder(data_dir).join("termos-models.json");
    let tmp = file.with_extension(format!("json.{}", std::process::id()));
    std::fs::write(&tmp, catalog(models).to_string())?;
    std::fs::rename(&tmp, &file)?;
    Ok(file)
}

/// The options that make Codex ask `model` at `url` (with `/v1`), before any
/// command of it: they hold for `codex`, `codex exec` and `codex resume`.
/// `theirs`: what the user gives Codex besides.
pub fn options(url: &str, model: &str, catalog: &Path, theirs: &[String]) -> Vec<String> {
    // Quoted by the rules of TOML, whatever is in a path.
    let text = |s: &str| toml_edit::Value::from(s).to_string();
    let provider = |key: &str| format!("model_providers.termos-local.{key}");
    // Codex warns at each start of a model among the settings, but takes
    // `--model` only once: the user's own then comes before the setting.
    let named = theirs
        .iter()
        .take_while(|a| *a != "--")
        .any(|a| a.starts_with("--model") || (a.starts_with("-m") && !a.starts_with("--")));
    let model = match named {
        true => ["-c".to_owned(), format!("model={}", text(model))],
        false => ["--model".to_owned(), model.to_owned()],
    };
    let settings = [
        ("model_provider".to_owned(), text("termos-local")),
        (provider("name"), text("TermOS")),
        (provider("base_url"), text(url)),
        (provider("env_key"), text(KEY_VARIABLE)),
        // A stream that broke off is asked for again, but not one that never
        // began five times more: each time the model reads everything.
        (provider("request_max_retries"), "0".to_owned()),
        (provider("stream_max_retries"), "3".to_owned()),
        (
            "model_catalog_json".to_owned(),
            text(&catalog.display().to_string()),
        ),
    ];
    let settings = settings
        .into_iter()
        .flat_map(|(key, value)| ["-c".to_owned(), format!("{key}={value}")]);
    model.into_iter().chain(settings).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::Accounts;

    fn read(file: &Path) -> String {
        std::fs::read_to_string(file).unwrap_or_else(|e| panic!("{}: {e}", file.display()))
    }

    #[test]
    fn the_folder_is_made_once_and_then_the_users() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (data, theirs) = (dir.path().join("data"), dir.path().join(".codex"));
        std::fs::create_dir_all(&theirs).expect("mkdir");
        std::fs::write(theirs.join("config.toml"), "model = \"theirs\"\n").expect("write");
        let (account, new) = prepare(&data, Some(&theirs)).expect("a folder");
        let ours = folder(&data);
        assert!(new && account.dir.as_deref() == Some(ours.as_path()));
        let made = read(&ours.join("config.toml"));
        // Nothing of the user's own settings, and it is valid.
        let settings: toml_edit::DocumentMut = made.parse().expect("TOML");
        assert!(settings.get("model").is_none());
        // Nor do its plugins and OpenAI's switches for them ask anybody.
        for off in ["plugins", "statsig_gates"] {
            assert_eq!(settings["features"][off].as_bool(), Some(false), "{off}");
        }
        #[cfg(unix)]
        for d in [&ours, ours.parent().expect("a folder")] {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(d).expect("a folder").permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "{}", d.display());
        }
        // What they tell every agent came later.
        assert!(!ours.join("AGENTS.md").exists());
        std::fs::write(theirs.join("AGENTS.md"), "Be brief.").expect("write");
        std::fs::write(ours.join("config.toml"), "mine = 1\n").expect("write");
        assert!(!prepare(&data, Some(&theirs)).expect("a folder").1);
        assert_eq!(read(&ours.join("AGENTS.md")), "Be brief.");
        assert_eq!(read(&ours.join("config.toml")), "mine = 1\n");
        // Their own for local models.
        std::fs::remove_file(ours.join("AGENTS.md")).expect("removed");
        std::fs::write(ours.join("AGENTS.md"), "Be loud.").expect("write");
        prepare(&data, Some(&theirs)).expect("a folder");
        assert_eq!(read(&ours.join("AGENTS.md")), "Be loud.");
        assert_eq!(read(&theirs.join("AGENTS.md")), "Be brief.");
    }

    /// Codex takes `--model` once before a command.
    #[test]
    fn the_users_own_model_comes_first() {
        let with = |theirs: &[&str]| {
            let theirs: Vec<String> = theirs.iter().map(|a| (*a).to_owned()).collect();
            options("http://127.0.0.1:9/v1", "org/m", Path::new("/c"), &theirs)[..2].to_vec()
        };
        for own in [
            &["-m", "org/x"][..],
            &["-morg/x"],
            &["--model", "org/x"],
            &["exec", "--model=org/x", "hello"],
        ] {
            assert_eq!(with(own), ["-c", "model=\"org/m\""], "{own:?}");
        }
        for none in [&["exec", "hello"][..], &["--", "-m is an option"], &[]] {
            assert_eq!(with(none), ["--model", "org/m"], "{none:?}");
        }
    }

    #[test]
    fn options_survive_a_windows_path() {
        let odd = r#"C:\Users\A "B" 'C'\new\termos-models.json"#;
        let all = options("http://127.0.0.1:9/v1", "org/model:q4", Path::new(odd), &[]);
        assert_eq!(all[..2], ["--model", "org/model:q4"]);
        let mut read = std::collections::BTreeMap::new();
        for pair in all[2..].chunks(2) {
            assert_eq!(pair[0], "-c");
            let (key, value) = pair[1].split_once('=').expect("a setting");
            // As Codex reads it.
            let doc: toml_edit::DocumentMut = format!("v = {value}").parse().expect("TOML");
            let v = &doc["v"];
            let v = v.as_str().map(str::to_owned);
            read.insert(key.to_owned(), v.unwrap_or_else(|| value.to_owned()));
        }
        assert_eq!(read["model_catalog_json"], odd);
        assert!(!read.contains_key("model"));
        assert_eq!(read["model_provider"], "termos-local");
        let of = |key: &str| read[&format!("model_providers.termos-local.{key}")].as_str();
        assert_eq!(of("base_url"), "http://127.0.0.1:9/v1");
        assert_eq!(of("env_key"), KEY_VARIABLE);
        assert_eq!(
            (of("request_max_retries"), of("stream_max_retries")),
            ("0", "3")
        );
    }

    #[test]
    fn the_catalog_leaves_room_for_a_summary() {
        let dir = tempfile::tempdir().expect("tempdir");
        prepare(dir.path(), None).expect("a folder");
        let models = [("org/a", 32_768), ("org/b", 131_072)].map(|(id, context)| Local {
            id: id.into(),
            context,
        });
        let file = write_catalog(dir.path(), &models).expect("written");
        let v: Value = serde_json::from_str(&read(&file)).expect("JSON");
        let of = |key: &str| -> Vec<&Value> {
            let all = v["models"].as_array().expect("models").iter();
            all.map(|m| &m[key]).collect()
        };
        assert_eq!(of("slug"), ["org/a", "org/b"]);
        assert_eq!(of("context_window"), [32_768, 131_072]);
        assert_eq!(of("auto_compact_token_limit"), [24_576, 98_304]);
        let prompt = of("base_instructions")[0].as_str().expect("a text");
        assert!(prompt.contains("*** Begin Patch") && prompt.len() < 3000);
        let left = std::fs::read_dir(folder(dir.path())).expect("a folder");
        assert_eq!(left.count(), 2, "no temporary file");
    }

    #[test]
    fn a_small_model_gets_few_of_termoss_tools() {
        let config = crate::cli_agents::codex_config(CONFIG, Path::new("/x/termos")).expect("one");
        let few = with_few_tools(&config).expect("one");
        let doc: toml_edit::DocumentMut = few.parse().expect("TOML");
        let tools = doc["mcp_servers"]["termos"]["enabled_tools"].as_array();
        let tools: Vec<_> = tools.expect("tools").iter().map(|t| t.as_str()).collect();
        assert_eq!(tools, TOOLS.map(Some));
        assert!(few.contains("# Codex's settings for models on this computer."));
        // The user's own list stays, and nothing is added without a server.
        let own = few.replace("\"read_output\", ", "");
        assert_eq!(with_few_tools(&own).expect("one"), own);
        assert_eq!(with_few_tools(CONFIG).expect("one"), CONFIG);
        let windows = CONFIG.replace('\n', "\r\n");
        assert_eq!(with_few_tools(&windows).expect("one"), windows);
    }

    /// No list of accounts has it, whatever is in its folder; what was said
    /// there is still among the days.
    #[test]
    fn a_local_window_is_no_account() {
        let dir = tempfile::tempdir().expect("tempdir");
        let user = dir.path().join("user");
        std::fs::create_dir_all(user.join(".codex")).expect("mkdir");
        let homes = |variable: Option<PathBuf>| {
            let all = Accounts::load(dir.path()).expect("accounts");
            let get = |k: &str| {
                let v = variable.as_ref().filter(|_| k == "CODEX_HOME")?;
                Some(v.display().to_string())
            };
            let homes = crate::talks::homes(Some(&all), &get, Some(&user));
            let names = homes.into_iter().map(|h| (h.account, h.dir));
            names.collect::<Vec<_>>()
        };
        let default = ("default".to_owned(), user.join(".codex"));
        assert_eq!(homes(None), std::slice::from_ref(&default));
        prepare(dir.path(), None).expect("a folder");
        let both = [default, (NAME.to_owned(), folder(dir.path()))];
        assert_eq!(homes(None), both);
        // Also when the agent there asks.
        assert_eq!(homes(Some(folder(dir.path()))), both);
        let all = Accounts::load(dir.path()).expect("accounts");
        assert_eq!(all.list(Tool::Codex).len(), 1);
        assert!(all.get(Tool::Codex, NAME).is_err());
        assert!(crate::accounts::check_name(NAME).is_err());
    }
}
