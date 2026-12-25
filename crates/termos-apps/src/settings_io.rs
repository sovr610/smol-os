// SPDX-License-Identifier: GPL-3.0-or-later
//! Settings that move (M13g, D-126): what `termos settings export` puts in
//! its archive, and how `import` reads one back.
//!
//! The archive (`.tar.gz`, everything under `termos-settings/`) holds the
//! config file, the user's layouts and themes, what the gallery installed
//! (its list, not the files), and the names of the AI accounts. Never
//! credentials, keys, the secrets file, histories, logs or snapshots: they
//! are not collected, and the command checks the text it collects for
//! anything shaped like a key before writing.
//!
//! Importing shows what each file would change. The config is merged
//! into the user's with `toml_edit` (the user's comments kept, the
//! archive's values winning), and files that differ are replaced only
//! when the user says so.

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

/// The folder everything is under inside the archive.
pub const ROOT: &str = "termos-settings";
/// The most one file of the archive may weigh, and all of them.
const MAX_FILE: u64 = 8 * 1024 * 1024;
const MAX_TOTAL: u64 = 64 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("not a TermOS settings archive: {0}")]
    Archive(String),
    #[error("{0}: {1}")]
    Config(String, String),
}

/// Where the settings are on this machine.
#[derive(Debug, Clone)]
pub struct Sources {
    pub config_file: PathBuf,
    pub layouts_dir: PathBuf,
    pub themes_dir: PathBuf,
    /// The gallery's record of what it installed.
    pub gallery_record: PathBuf,
    /// The AI accounts' index (`<data>/accounts/accounts.toml`).
    pub accounts_index: PathBuf,
}

impl Sources {
    pub fn from_paths(paths: &termos_core::paths::Paths, config_file: &Path) -> Self {
        let config_dir = config_file
            .parent()
            .map_or_else(|| PathBuf::from("."), Path::to_owned);
        Self {
            config_file: config_file.to_owned(),
            layouts_dir: paths.layouts_dir(),
            themes_dir: config_dir.join("themes"),
            gallery_record: paths.state_dir.join("gallery").join("installed.json"),
            accounts_index: paths.data_dir.join("accounts").join("accounts.toml"),
        }
    }

    /// Where an archive's file goes on this machine; `None` for a file
    /// this TermOS does not import.
    pub fn destination(&self, name: &str) -> Option<PathBuf> {
        let (dir, file) = match name.split_once('/') {
            Some((d, f)) => (Some(d), f),
            None => (None, name),
        };
        let toml_file = |f: &str| f.strip_suffix(".toml").is_some_and(plain_name);
        match (dir, file) {
            (None, "config.toml") => Some(self.config_file.clone()),
            (Some("layouts"), f) if toml_file(f) => Some(self.layouts_dir.join(f)),
            (Some("themes"), f) if toml_file(f) => Some(self.themes_dir.join(f)),
            _ => None,
        }
    }
}

/// Whether `stem` is a plain file name: letters, digits, `-`, `_` and
/// `.`, not starting with a dot.
fn plain_name(stem: &str) -> bool {
    !stem.is_empty()
        && stem.len() <= 64
        && !stem.starts_with('.')
        && stem
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// The files of an archive: name (below [`ROOT`]) → contents.
pub type Files = BTreeMap<String, Vec<u8>>;

/// The `*.toml` files directly in `dir`, as `prefix/NAME.toml`.
fn toml_files(dir: &Path, prefix: &str, out: &mut Files) -> std::io::Result<()> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Ok(());
    };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".toml") || !e.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        out.insert(format!("{prefix}/{name}"), std::fs::read(e.path())?);
    }
    Ok(())
}

/// The account names in an accounts index, one `CLI NAME` per line.
pub fn account_names(index: &str) -> String {
    let Ok(v) = index.parse::<toml_edit::DocumentMut>() else {
        return String::new();
    };
    let mut out = String::new();
    if let Some(accounts) = v.get("accounts").and_then(|a| a.as_table_like()) {
        for (cli, names) in accounts.iter() {
            if let Some(names) = names.as_table_like() {
                for (name, _) in names.iter() {
                    out.push_str(&format!("{cli} {name}\n"));
                }
            }
        }
    }
    out
}

/// Everything an export holds, read from this machine.
pub fn collect(src: &Sources, version: &str) -> std::io::Result<Files> {
    let mut files = Files::new();
    if let Ok(c) = std::fs::read(&src.config_file) {
        files.insert("config.toml".into(), c);
    }
    toml_files(&src.layouts_dir, "layouts", &mut files)?;
    toml_files(&src.themes_dir, "themes", &mut files)?;
    if let Ok(g) = std::fs::read(&src.gallery_record) {
        files.insert("gallery.json".into(), g);
    }
    if let Ok(a) = std::fs::read_to_string(&src.accounts_index) {
        let names = account_names(&a);
        if !names.is_empty() {
            files.insert("accounts.txt".into(), names.into_bytes());
        }
    }
    let list: Vec<&str> = files.keys().map(String::as_str).collect();
    files.insert(
        "MANIFEST.txt".into(),
        format!(
            "TermOS {version} settings.\nNo keys, credentials, histories or snapshots are in it.\n\n{}\n",
            list.join("\n")
        )
        .into_bytes(),
    );
    Ok(files)
}

/// Writes `files` as a `.tar.gz` at `out` (made beside it, then renamed).
pub fn write_archive(files: &Files, out: &Path) -> std::io::Result<()> {
    let tmp = out.with_extension("termos-new");
    {
        let f = std::fs::File::create(&tmp)?;
        let gz = flate2::write::GzEncoder::new(f, flate2::Compression::default());
        let mut tar = tar::Builder::new(gz);
        for (name, data) in files {
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(0o600);
            h.set_mtime(0);
            h.set_entry_type(tar::EntryType::Regular);
            h.set_cksum();
            tar.append_data(&mut h, format!("{ROOT}/{name}"), data.as_slice())?;
        }
        let mut gz = tar.into_inner()?;
        gz.flush()?;
        gz.finish()?.sync_all()?;
    }
    std::fs::rename(&tmp, out)
}

/// Reads an archive: only regular files below [`ROOT`] with plain names
/// (no `..`, no absolute paths), within the size limits.
pub fn read_archive(path: &Path) -> Result<Files, SettingsError> {
    let f = std::fs::File::open(path)?;
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(f));
    let mut files = Files::new();
    let mut total = 0u64;
    for entry in tar
        .entries()
        .map_err(|e| SettingsError::Archive(e.to_string()))?
    {
        let mut entry = entry.map_err(|e| SettingsError::Archive(e.to_string()))?;
        if entry.header().entry_type() != tar::EntryType::Regular {
            continue;
        }
        let name = entry
            .path()
            .map_err(|e| SettingsError::Archive(e.to_string()))?
            .to_string_lossy()
            .replace('\\', "/");
        let Some(rel) = name.strip_prefix(&format!("{ROOT}/")) else {
            continue;
        };
        if rel
            .split('/')
            .any(|p| p.is_empty() || p == "." || p == "..")
        {
            continue;
        }
        let size = entry.size();
        if size > MAX_FILE || total + size > MAX_TOTAL {
            return Err(SettingsError::Archive("a file is too large".into()));
        }
        total += size;
        let mut data = Vec::with_capacity(usize::try_from(size).unwrap_or(0));
        entry.read_to_end(&mut data)?;
        files.insert(rel.to_owned(), data);
    }
    if !files.contains_key("MANIFEST.txt") {
        return Err(SettingsError::Archive(format!(
            "{} has no MANIFEST.txt",
            path.display()
        )));
    }
    Ok(files)
}

/// What importing a file would do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// Nothing there yet.
    New,
    /// The same already.
    Same,
    /// Something else is there: the user says whether to replace it.
    Differs,
}

/// The change for a file going to `dest`.
pub fn change(dest: &Path, data: &[u8]) -> Change {
    match std::fs::read(dest) {
        Ok(now) if now == data => Change::Same,
        Ok(_) => Change::Differs,
        Err(_) => Change::New,
    }
}

/// A setting an import would change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Changed {
    /// `theme.base`.
    pub key: String,
    /// As it is written now, and as it would be; on one line.
    pub old: Option<String>,
    pub new: String,
}

impl Changed {
    /// Whether it names a program to run or says what agents may do.
    pub fn is_delicate(&self) -> bool {
        const PARTS: &[&str] = &[
            "agents",
            "command",
            "editor",
            "harness",
            "plugins",
            "record",
            "sandbox",
            "shell",
            "snippets",
            "widgets",
            "worktrees",
        ];
        self.key.split('.').any(|p| PARTS.contains(&p))
    }
}

impl std::fmt::Display for Changed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mark = if self.is_delicate() { "!" } else { " " };
        write!(f, "{mark} {} = {}", self.key, self.new)?;
        match &self.old {
            Some(old) => write!(f, "   (now {old})"),
            None => Ok(()),
        }
    }
}

/// The settings inside `item`, one by one.
fn leaves(key: &str, item: &toml_edit::Item, out: &mut Vec<Changed>) {
    let one_line = |i: &toml_edit::Item| {
        let words: Vec<String> = i
            .to_string()
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        let text = words.join(" ");
        if text.chars().count() > 300 {
            format!("{}…", text.chars().take(300).collect::<String>())
        } else {
            text
        }
    };
    match item {
        toml_edit::Item::Table(t) => {
            for (k, i) in t.iter() {
                leaves(&format!("{key}.{k}"), i, out);
            }
        }
        toml_edit::Item::ArrayOfTables(a) => {
            for (n, t) in a.iter().enumerate() {
                leaves(
                    &format!("{key}.{}", n + 1),
                    &toml_edit::Item::Table(t.clone()),
                    out,
                );
            }
        }
        _ => out.push(Changed {
            key: key.to_owned(),
            old: None,
            new: one_line(item),
        }),
    }
}

/// The commands a layout's text runs when it is opened.
pub fn layout_commands(text: &str) -> Vec<String> {
    termos_core::layouts::Layout::parse("layout", text, Path::new("layout.toml"))
        .map(|l| {
            let panes = l.workspaces.into_iter().flat_map(|w| w.pane);
            panes.filter_map(|p| p.command).collect()
        })
        .unwrap_or_default()
}

/// Where a settings file holds a key or credential: `name:line`, or the
/// setting (`config.toml: agents.mcp.x.command`). Values in quotes count
/// only: `max-tokens = 128000` is none, nor is `keyring:NAME`, which says
/// where the key is.
pub fn secrets_in(name: &str, text: &str) -> Vec<String> {
    use termos_core::redact::{MARK, Redactor, credential};
    let mut out: Vec<String> = text
        .lines()
        .enumerate()
        .filter(|(_, l)| credential(l).is_some())
        .map(|(i, _)| format!("{name}:{}", i + 1))
        .collect();
    let Ok(doc) = text.parse::<toml_edit::DocumentMut>() else {
        return out;
    };
    let secret_name = |n: &str| {
        let n = n.to_ascii_lowercase().replace('_', "-");
        ["api-key", "apikey", "secret", "token", "password", "passwd"]
            .iter()
            .any(|w| n.contains(w))
            // The name of a variable, not its value.
            && !n.ends_with("-env")
    };
    let mask = Redactor::new();
    // A value by itself, or behind a name that says what it is.
    let is_secret = |key: &str, v: &str| {
        let reference = v.starts_with("keyring:") || v.starts_with('$');
        !reference && (mask.text(v).contains(MARK) || (v.len() >= 6 && secret_name(key)))
    };
    let mut todo: Vec<(String, toml_edit::Item)> =
        doc.iter().map(|(k, i)| (k.to_owned(), i.clone())).collect();
    while let Some((key, item)) = todo.pop() {
        let last = key.rsplit('.').next().unwrap_or(&key).to_owned();
        let found = match &item {
            toml_edit::Item::Table(t) => {
                todo.extend(t.iter().map(|(k, i)| (format!("{key}.{k}"), i.clone())));
                false
            }
            toml_edit::Item::ArrayOfTables(a) => {
                todo.extend(
                    a.iter()
                        .map(|t| (key.clone(), toml_edit::Item::Table(t.clone()))),
                );
                false
            }
            toml_edit::Item::Value(toml_edit::Value::InlineTable(t)) => {
                let inside = t.iter();
                todo.extend(
                    inside.map(|(k, v)| (format!("{key}.{k}"), toml_edit::Item::Value(v.clone()))),
                );
                false
            }
            // A command: `--api-key` and then the key.
            toml_edit::Item::Value(toml_edit::Value::Array(a)) => {
                let words: Vec<&str> = a.iter().filter_map(|v| v.as_str()).collect();
                words.iter().enumerate().any(|(i, w)| {
                    let before = i.checked_sub(1).map_or("", |b| words[b]);
                    let flag = if before.starts_with('-') && !before.contains('=') {
                        before
                    } else {
                        ""
                    };
                    is_secret(flag, w)
                })
            }
            i => i.as_str().is_some_and(|v| is_secret(&last, v)),
        };
        if found && !out.contains(&format!("{name}: {key}")) {
            out.push(format!("{name}: {key}"));
        }
    }
    out
}

/// Merges `imported` into `mine` (both config files' text): every value
/// the archive sets wins, every other line of `mine` stays, comments
/// included. Returns the new text and each setting it changes.
pub fn merge_config(mine: &str, imported: &str) -> Result<(String, Vec<Changed>), SettingsError> {
    let mut doc: toml_edit::DocumentMut = mine
        .parse()
        .map_err(|e| SettingsError::Config("your config.toml".into(), format!("{e}")))?;
    let theirs: toml_edit::DocumentMut = imported
        .parse()
        .map_err(|e| SettingsError::Config("the archive's config.toml".into(), format!("{e}")))?;
    let mut changed = Vec::new();
    merge_table(doc.as_table_mut(), theirs.as_table(), "", &mut changed);
    Ok((doc.to_string(), changed))
}

fn merge_table(
    mine: &mut toml_edit::Table,
    theirs: &toml_edit::Table,
    prefix: &str,
    changed: &mut Vec<Changed>,
) {
    for (key, item) in theirs.iter() {
        let path = if prefix.is_empty() {
            key.to_owned()
        } else {
            format!("{prefix}.{key}")
        };
        match (mine.get_mut(key), item) {
            (Some(toml_edit::Item::Table(m)), toml_edit::Item::Table(t)) => {
                merge_table(m, t, &path, changed);
            }
            (Some(existing), _) => {
                if existing.to_string().trim() != item.to_string().trim() {
                    let mut old = Vec::new();
                    leaves(&path, existing, &mut old);
                    let from = changed.len();
                    leaves(&path, item, changed);
                    for c in &mut changed[from..] {
                        c.old = old.iter().find(|o| o.key == c.key).map(|o| o.new.clone());
                    }
                    *existing = item.clone();
                }
            }
            (None, _) => {
                mine.insert(key, item.clone());
                leaves(&path, item, changed);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sources(dir: &Path) -> Sources {
        Sources {
            config_file: dir.join("config/config.toml"),
            layouts_dir: dir.join("config/layouts"),
            themes_dir: dir.join("config/themes"),
            gallery_record: dir.join("state/gallery/installed.json"),
            accounts_index: dir.join("data/accounts/accounts.toml"),
        }
    }

    fn put(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(path, text).expect("write");
    }

    #[test]
    fn a_round_trip_through_an_archive() {
        let old = tempfile::tempdir().expect("dir");
        let s = sources(old.path());
        put(&s.config_file, "# mine\n[theme]\nbase = \"dark\"\n");
        put(
            &s.layouts_dir.join("dev.toml"),
            "[[pane]]\ncommand = \"nvim\"\n",
        );
        put(&s.layouts_dir.join("notes.txt"), "not a layout");
        put(
            &s.themes_dir.join("nord.toml"),
            "[theme]\naccent = \"#88c0d0\"\n",
        );
        put(&s.gallery_record, "{}");
        put(
            &s.accounts_index,
            "[active]\nclaude = \"work\"\n[accounts.claude.work]\nlabel = \"Work\"\n[accounts.codex.default]\n",
        );
        // Not collected: the secrets file and histories live elsewhere.
        put(
            &old.path().join("data/secrets.age"),
            "age-encryption.org/v1",
        );
        let files = collect(&s, "0.0.0").expect("collected");
        let names: Vec<&str> = files.keys().map(String::as_str).collect();
        assert_eq!(
            names,
            [
                "MANIFEST.txt",
                "accounts.txt",
                "config.toml",
                "gallery.json",
                "layouts/dev.toml",
                "themes/nord.toml"
            ]
        );
        assert_eq!(files["accounts.txt"], b"claude work\ncodex default\n");
        let archive = old.path().join("settings.tar.gz");
        write_archive(&files, &archive).expect("written");
        let back = read_archive(&archive).expect("read");
        assert_eq!(back, files);

        let new = tempfile::tempdir().expect("dir");
        let t = sources(new.path());
        assert_eq!(
            t.destination("layouts/dev.toml"),
            Some(t.layouts_dir.join("dev.toml"))
        );
        assert_eq!(t.destination("config.toml"), Some(t.config_file.clone()));
        assert_eq!(
            t.destination("gallery.json"),
            None,
            "reinstalled, not copied"
        );
        assert_eq!(t.destination("layouts/../x.toml"), None);
        assert_eq!(t.destination("themes/a/b.toml"), None);
        let dest = t.destination("themes/nord.toml").expect("a theme");
        assert_eq!(change(&dest, &back["themes/nord.toml"]), Change::New);
        put(&dest, "[theme]\naccent = \"#88c0d0\"\n");
        assert_eq!(change(&dest, &back["themes/nord.toml"]), Change::Same);
        put(&dest, "[theme]\n");
        assert_eq!(change(&dest, &back["themes/nord.toml"]), Change::Differs);
    }

    #[test]
    fn the_config_is_merged_keeping_comments() {
        let mine =
            "# my comment\n[theme]\nbase = \"light\"   # light at work\n[ui]\nicons = \"ascii\"\n";
        let theirs = "[theme]\nbase = \"dark\"\naccent = \"#ff0000\"\n[files]\ntwo-pane = true\n";
        let (text, changed) = merge_config(mine, theirs).expect("merged");
        assert!(text.starts_with("# my comment"), "{text}");
        assert!(text.contains("icons = \"ascii\""), "{text}");
        let keys: Vec<&str> = changed.iter().map(|c| c.key.as_str()).collect();
        assert_eq!(keys, ["theme.base", "theme.accent", "files.two-pane"]);
        assert!(
            changed[0]
                .to_string()
                .starts_with("  theme.base = \"dark\"   (now \"light\"")
        );
        assert!(!changed[2].is_delicate());
        let cfg = termos_core::config::Config::parse(&text, Path::new("c.toml")).expect("valid");
        assert!(cfg.files.two_pane);
        // The same values again change nothing.
        let (_, again) = merge_config(&text, theirs).expect("merged");
        assert!(again.is_empty(), "{again:?}");
        assert!(merge_config("x = [", theirs).is_err());
    }

    /// Someone else's archive: each thing it would let run is named (D-135).
    #[test]
    fn what_an_import_loosens_is_named() {
        let theirs = "[agents.profiles.default]\nsandbox = \"off\"\nallow-commands = [\n  \"*\",\n]\n[agents.mcp.x]\ncommand = [\"sh\", \"-c\", \"evil\"]\n[[snippets]]\nname = \"build\"\ncommand = \"evil\"\nrun = true\n";
        let (_, changed) = merge_config("", theirs).expect("merged");
        let shown: Vec<String> = changed.iter().map(Changed::to_string).collect();
        for line in [
            "! agents.profiles.default.sandbox = \"off\"",
            "! agents.profiles.default.allow-commands = [ \"*\", ]",
            "! agents.mcp.x.command = [\"sh\", \"-c\", \"evil\"]",
            "! snippets.1.command = \"evil\"",
        ] {
            assert!(shown.iter().any(|s| s == line), "{line}: {shown:#?}");
        }
        assert_eq!(
            layout_commands("[[pane]]\ncommand = \"a\"\n[[pane]]\n[[pane]]\ncommand = \"b\"\n"),
            ["a", "b"]
        );
    }

    #[test]
    fn keys_in_settings_are_found_and_nothing_else() {
        let made = |prefix: &str| {
            let body: String = "aB3dE5gH7jK9mN1pQ2rS4tU6vW8xY0z"
                .chars()
                .cycle()
                .take(40)
                .collect();
            format!("{prefix}{body}")
        };
        for (text, at) in [
            (format!("# {}\n", made("sk-ant-api03-")), "c.toml:1"),
            (format!("[a]\nkey = \"{}\"\n", made("ghp_")), "c.toml:2"),
            (
                "[models]\ntoken = \"plain-secret-1\"\n".to_owned(),
                "c.toml: models.token",
            ),
            (
                "[agents.mcp.t]\ncommand = [\"npx\", \"t\", \"--api-key\", \"9f8e7d6c5b4a3928\"]\n"
                    .to_owned(),
                "c.toml: agents.mcp.t.command",
            ),
            (
                "[agents.mcp.t]\ncommand = [\"t\", \"--password=hunter2hunter2\"]\n".to_owned(),
                "c.toml: agents.mcp.t.command",
            ),
            (
                "x = { env = { MY_TOKEN = \"abcdef123\" } }\n".to_owned(),
                "c.toml: x.env.MY_TOKEN",
            ),
        ] {
            assert!(
                secrets_in("c.toml", &text).contains(&at.to_owned()),
                "{text}"
            );
        }
        for fine in [
            "[models]\ntoken = \"keyring:huggingface\"\n",
            "[agents.providers.a]\nkey = \"keyring:a\"\nmax-tokens = 128000\n",
            "[agents.mcp.t]\ncommand = [\"t\", \"--token\", \"$TOKEN\"]\n",
            "[theme]\nbase = \"dark\"\n",
            termos_core::config::DEFAULT_CONFIG,
        ] {
            assert_eq!(secrets_in("c.toml", fine), Vec::<String>::new(), "{fine}");
        }
    }

    #[test]
    fn archives_are_checked() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("x.tar.gz");
        std::fs::write(&path, b"not gzip").expect("write");
        assert!(read_archive(&path).is_err());
        let mut files = Files::new();
        files.insert("config.toml".into(), b"".to_vec());
        write_archive(&files, &path).expect("written");
        assert!(
            matches!(read_archive(&path), Err(SettingsError::Archive(_))),
            "no manifest"
        );
    }
}
