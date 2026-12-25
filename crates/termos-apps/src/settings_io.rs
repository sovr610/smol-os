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
use std::sync::LazyLock;

use regex::Regex;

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
    /// `theme.base`; one of a list of named tables by its name
    /// (`snippets.build.command`).
    pub key: String,
    /// As it is written now (`None`: not set), and as it would be (`None`:
    /// it goes); on one line.
    pub old: Option<String>,
    pub new: Option<String>,
}

impl Changed {
    /// Whether it can name a program to run, or say what agents may do:
    /// all but the settings that only change how TermOS looks and feels.
    pub fn is_delicate(&self) -> bool {
        const PLAIN: &[&str] = &[
            "bluetooth",
            "center",
            "clipboard",
            "clock",
            "files",
            "floats",
            "graphics",
            "hints",
            "keys",
            "kms",
            "mouse",
            "notifications",
            "power",
            "prefix",
            "processes",
            "quick",
            "repeat-time-ms",
            "scrollback",
            "sound",
            "status",
            "theme",
            "tutorial",
            "ui",
            "whichkey",
        ];
        !PLAIN.contains(&self.key.split('.').next().unwrap_or_default())
    }
}

impl std::fmt::Display for Changed {
    /// All of a delicate one; others are cut when they are very long.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use termos_core::trust::visible;
        let shown = |v: &String| {
            let v = visible(v);
            if self.is_delicate() || v.chars().count() <= 300 {
                v
            } else {
                format!("{}…", v.chars().take(300).collect::<String>())
            }
        };
        let mark = if self.is_delicate() { "!" } else { " " };
        let key = visible(&self.key);
        match (&self.old, &self.new) {
            (None, Some(new)) => write!(f, "{mark} {key} = {}", shown(new)),
            (Some(old), Some(new)) => {
                write!(f, "{mark} {key} = {}   (now {})", shown(new), shown(old))
            }
            (Some(old), None) => write!(f, "{mark} {key} goes   (now {})", shown(old)),
            (None, None) => write!(f, "{mark} {key}"),
        }
    }
}

/// The tables of a list of them, `[[snippets]]` or `snippets = [{…}]`.
fn as_tables(item: &toml_edit::Item) -> Option<Vec<toml_edit::Item>> {
    let list = item.clone().into_array_of_tables().ok()?;
    Some(
        list.iter()
            .map(|t| toml_edit::Item::Table(t.clone()))
            .collect(),
    )
}

/// What a table in a list is known by: its name, else its place.
fn label(n: usize, table: &toml_edit::Item) -> String {
    let name = table.get("name").and_then(toml_edit::Item::as_str);
    name.map_or_else(|| (n + 1).to_string(), str::to_owned)
}

/// The settings inside `item`, one by one, however its tables are written.
fn leaves(key: &str, item: &toml_edit::Item, out: &mut Vec<(String, String)>) {
    if let Some(t) = item.as_table_like() {
        for (k, i) in t.iter() {
            leaves(&format!("{key}.{k}"), i, out);
        }
    } else if let Some(tables) = as_tables(item) {
        for (n, t) in tables.iter().enumerate() {
            leaves(&format!("{key}.{}", label(n, t)), t, out);
        }
    } else if let Some(v) = item.as_value() {
        let text = v.clone().decorated("", "").to_string();
        let words: Vec<&str> = text.split_whitespace().collect();
        out.push((key.to_owned(), words.join(" ")));
    }
}

/// What changes when `new` takes the place of `old`.
fn differences(
    key: &str,
    old: Option<&toml_edit::Item>,
    new: &toml_edit::Item,
    changed: &mut Vec<Changed>,
) {
    let (mut before, mut after) = (Vec::new(), Vec::new());
    if let Some(old) = old {
        leaves(key, old, &mut before);
    }
    leaves(key, new, &mut after);
    for (k, v) in &after {
        let was = before.iter().find(|(b, _)| b == k).map(|(_, v)| v.clone());
        if was.as_ref() != Some(v) {
            changed.push(Changed {
                key: k.clone(),
                old: was,
                new: Some(v.clone()),
            });
        }
    }
    for (k, v) in before {
        if !after.iter().any(|(a, _)| *a == k) {
            changed.push(Changed {
                key: k,
                old: Some(v),
                new: None,
            });
        }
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

/// Whether `value` can be a secret at all: not where one is kept
/// (`keyring:NAME`, `$NAME`, a file), nor what stands for one (`{token}`).
fn is_value(v: &str) -> bool {
    let path = ["~/", "./"].iter().any(|p| v.starts_with(p))
        || (v.starts_with('/') && v.matches('/').count() > 1);
    // `id=npmrc,src=.npmrc`; a key can end with `=`.
    let settings = v.trim_end_matches('=').contains('=');
    v.len() >= 6
        && !path
        && !settings
        && !v.starts_with("keyring:")
        && !v.starts_with('$')
        && !(v.starts_with('{') && v.ends_with('}'))
        && !termos_core::redact::is_placeholder(v)
}

/// Whether `value` is a secret by the name it is given (a setting, a
/// variable, an option).
fn is_named_secret(name: &str, value: &str) -> bool {
    let n = name
        .trim_start_matches('-')
        .to_ascii_lowercase()
        .replace('_', "-");
    let is = |words: &[&str]| words.iter().any(|w| n.contains(w));
    let ends = |words: &[&str]| words.iter().any(|w| n.ends_with(w));
    let said = is(&[
        "api-key",
        "apikey",
        "authorization",
        "credential",
        "passphrase",
        "passwd",
        "password",
        "secret",
        "token",
    ]) && !ends(&[
        "-cmd", "-command", "-dir", "-env", "-file", "-id", "-name", "-path", "-url",
    ]) && !(n.ends_with("tokens") && value.chars().all(|c| c.is_ascii_digit()));
    // `prefix-key = "ctrl+b"` is none, `OPENAI_KEY` with a long value is.
    let lower = value.to_ascii_lowercase();
    let random = value.len() >= 12
        && value.contains(|c: char| c.is_ascii_digit())
        && value.contains(|c: char| c.is_ascii_alphabetic())
        && !value.contains(char::is_whitespace)
        && !["ctrl", "alt", "shift", "super"]
            .iter()
            .any(|m| lower.contains(m));
    let likely = ["key", "pat", "auth"].contains(&n.as_str()) || ends(&["-key", "-pat", "-auth"]);
    (said || (likely && random)) && is_value(value)
}

/// Whether a text (a command, a comment, an address) has a secret in it.
fn says_secret(text: &str) -> bool {
    static NAMED: LazyLock<Regex> = LazyLock::new(|| {
        // `NAME=value`, `name: value`, `--name value`.
        Regex::new(r#"([A-Za-z0-9_\-]+)["']?(?:\s*[:=]\s*|\s+)["']?(?:(?i:basic|bearer|token)\s+)?([^\s"',;&]+)"#)
            .expect("a valid built-in pattern")
    });
    static ADDRESS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"://[^/\s:@"']*:([^/\s@"']+)@|[?&](?i:[a-z0-9_\-]*(?:key|token|secret|password|auth|sig))=([^&\s"']+)"#)
            .expect("a valid built-in pattern")
    });
    if termos_core::redact::key_shaped(text) {
        return true;
    }
    // From each word: a pair can begin at what ends another.
    let named = text
        .char_indices()
        .filter(|(i, _)| *i == 0 || text[..*i].ends_with(|c: char| !is_word(c)))
        .filter_map(|(i, _)| {
            NAMED
                .captures_at(text, i)
                .filter(|c| c.get(0).is_some_and(|m| m.start() == i))
        })
        .any(|c| {
            let option = c[1].starts_with('-');
            let whole = c.get(0).map_or("", |m| m.as_str());
            // `the token: stored in the keyring` is words.
            let words = whole[c[1].len()..].contains(": ") && termos_core::redact::is_word(&c[2]);
            // Only an option's value comes after a blank.
            let given = option
                || whole[c[1].len()..]
                    .trim_start_matches(['"', '\'', ' '])
                    .starts_with([':', '=']);
            given && !words && is_named_secret(&c[1], &c[2])
        });
    named
        || ADDRESS.captures_iter(text).any(|c| {
            c.get(1)
                .or_else(|| c.get(2))
                .is_some_and(|v| is_value(v.as_str()))
        })
}

fn is_word(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-')
}

/// The settings in `item` that hold a secret.
fn secret_settings(key: &str, item: &toml_edit::Item, out: &mut Vec<String>) {
    let last = key.rsplit('.').next().unwrap_or(key);
    let secret = if let Some(t) = item.as_table_like() {
        for (k, i) in t.iter() {
            let key = if key.is_empty() {
                k.to_owned()
            } else {
                format!("{key}.{k}")
            };
            secret_settings(&key, i, out);
        }
        false
    } else if let Some(tables) = as_tables(item) {
        for (n, t) in tables.iter().enumerate() {
            secret_settings(&format!("{key}.{}", label(n, t)), t, out);
        }
        false
    } else if let Some(list) = item.as_array() {
        // A command: `--api-key` and then the key.
        let words: Vec<&str> = list.iter().filter_map(|v| v.as_str()).collect();
        words.iter().enumerate().any(|(i, w)| {
            let option = i.checked_sub(1).map(|b| words[b]);
            let option = option.filter(|o| o.starts_with('-') && !o.contains('='));
            says_secret(w) || option.is_some_and(|o| is_named_secret(o, w))
        })
    } else {
        item.as_str()
            .is_some_and(|v| is_named_secret(last, v) || says_secret(v))
    };
    if secret && !out.iter().any(|k| k == key) {
        out.push(key.to_owned());
    }
}

/// Where a settings file holds a key or credential: `name:line`, or the
/// setting (`config.toml: agents.mcp.x.command`). Judged by the place it
/// is in: `max-tokens = 128000` is none, nor is `keyring:NAME`, which says
/// where the key is. A file that cannot be read as TOML cannot be judged,
/// so it is named too.
pub fn secrets_in(name: &str, text: &str) -> Vec<String> {
    let is_toml = name.ends_with(".toml");
    let doc = text.parse::<toml_edit::DocumentMut>();
    let comment = |l: &str| {
        let Some((_, c)) = l.split_once('#').filter(|_| is_toml) else {
            return false;
        };
        let c = c.trim_start_matches('#').trim();
        // A setting that is commented out, or words.
        match c.parse::<toml_edit::DocumentMut>() {
            Ok(d) => {
                let mut found = Vec::new();
                secret_settings("", d.as_item(), &mut found);
                !found.is_empty()
            }
            Err(_) => says_secret(c),
        }
    };
    let mut out: Vec<String> = text
        .lines()
        .enumerate()
        .filter(|(_, l)| termos_core::redact::credential(l).is_some() || comment(l))
        .map(|(i, _)| format!("{name}:{}", i + 1))
        .collect();
    if !is_toml {
        return out;
    }
    match doc {
        Ok(doc) => {
            let mut found = Vec::new();
            secret_settings("", doc.as_item(), &mut found);
            out.extend(found.iter().map(|k| format!("{name}: {k}")));
        }
        Err(_) => out.push(format!("{name} (not valid TOML, so it cannot be checked)")),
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
    merge_table(
        doc.as_table_mut(),
        theirs.as_table(),
        "",
        false,
        &mut changed,
    );
    Ok((doc.to_string(), changed))
}

/// `item` for another file: its tables go where they are put, not where
/// they were in theirs, and without the comments around them there.
fn moved(mut item: toml_edit::Item) -> toml_edit::Item {
    fn clear_table(t: &mut toml_edit::Table) {
        t.set_position(None);
        t.decor_mut().clear();
        for (mut key, i) in t.iter_mut() {
            key.leaf_decor_mut().clear();
            clear(i);
        }
    }
    fn clear(item: &mut toml_edit::Item) {
        match item {
            toml_edit::Item::Table(t) => clear_table(t),
            toml_edit::Item::ArrayOfTables(a) => a.iter_mut().for_each(clear_table),
            toml_edit::Item::Value(v) => v.decor_mut().clear(),
            toml_edit::Item::None => {}
        }
    }
    clear(&mut item);
    item
}

/// Puts `new` in the place of `old`, whose comment beside it stays.
/// `inline`: where only values fit.
fn put(old: &mut toml_edit::Item, new: &toml_edit::Item, inline: bool) {
    let mut new = moved(new.clone());
    if inline {
        new = new.into_value().map_or_else(|i| i, toml_edit::Item::Value);
    }
    if let (Some(old), Some(v)) = (old.as_value(), new.as_value_mut()) {
        *v.decor_mut() = old.decor().clone();
    }
    *old = new;
}

/// Makes the settings of `mine` those of `theirs`; what is the same already
/// is not touched.
fn become_like(
    mine: &mut dyn toml_edit::TableLike,
    theirs: &dyn toml_edit::TableLike,
    inline: bool,
) {
    let gone: Vec<String> = mine
        .iter()
        .filter(|(k, _)| !theirs.contains_key(k))
        .map(|(k, _)| k.to_owned())
        .collect();
    for k in gone {
        mine.remove(&k);
    }
    for (k, new) in theirs.iter() {
        match mine.get_mut(k).filter(|i| !i.is_none()) {
            Some(old) => {
                let mut changed = Vec::new();
                differences(k, Some(old), new, &mut changed);
                if !changed.is_empty() {
                    put(old, new, inline);
                }
            }
            None => {
                mine.insert(k, moved(new.clone()));
            }
        }
    }
}

/// Merges two lists of named tables: theirs in place of mine of the same
/// name, and the rest of both. Whether it could: some may have no name.
fn merge_by_name(
    path: &str,
    mine: &mut toml_edit::Item,
    theirs: &toml_edit::Item,
    changed: &mut Vec<Changed>,
) -> bool {
    let name = |t: &toml_edit::Item| t.get("name")?.as_str().map(str::to_owned);
    let (Some(old), Some(new)) = (as_tables(mine), as_tables(theirs)) else {
        return false;
    };
    let named = |l: &[toml_edit::Item]| l.iter().map(name).collect::<Option<Vec<_>>>();
    let (Some(old_names), Some(new_names)) = (named(&old), named(&new)) else {
        return false;
    };
    for (n, t) in new_names.iter().zip(&new) {
        let at = old_names.iter().position(|o| o == n);
        let path = format!("{path}.{n}");
        differences(&path, at.map(|i| &old[i]), t, changed);
        let Some(like) = t.as_table_like() else {
            continue;
        };
        match mine {
            toml_edit::Item::ArrayOfTables(a) => match at.and_then(|i| a.get_mut(i)) {
                Some(m) => become_like(m, like, false),
                None => {
                    if let Ok(t) = moved(t.clone()).into_table() {
                        a.push(t);
                    }
                }
            },
            toml_edit::Item::Value(toml_edit::Value::Array(a)) => {
                let there = at
                    .and_then(|i| a.get_mut(i))
                    .and_then(toml_edit::Value::as_inline_table_mut);
                match there {
                    Some(m) => become_like(m, like, true),
                    None => {
                        if let Ok(v) = moved(t.clone()).into_value() {
                            a.push(v);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    true
}

/// `inline`: `mine` is written `{ … }`, where only values fit.
fn merge_table(
    mine: &mut dyn toml_edit::TableLike,
    theirs: &dyn toml_edit::TableLike,
    prefix: &str,
    inline: bool,
    changed: &mut Vec<Changed>,
) {
    for (key, item) in theirs.iter() {
        let path = if prefix.is_empty() {
            key.to_owned()
        } else {
            format!("{prefix}.{key}")
        };
        let Some(existing) = mine.get_mut(key).filter(|i| !i.is_none()) else {
            differences(&path, None, item, changed);
            mine.insert(key, moved(item.clone()));
            continue;
        };
        if let Some(t) = item.as_table_like() {
            let inline = existing.is_inline_table();
            if let Some(m) = existing.as_table_like_mut() {
                merge_table(m, t, &path, inline, changed);
                continue;
            }
        }
        if merge_by_name(&path, existing, item, changed) {
            continue;
        }
        let from = changed.len();
        differences(&path, Some(existing), item, changed);
        if changed.len() > from {
            put(existing, item, inline);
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
            "! snippets.build.command = \"evil\"",
        ] {
            assert!(shown.iter().any(|s| s == line), "{line}: {shown:#?}");
        }
        assert_eq!(
            layout_commands("[[pane]]\ncommand = \"a\"\n[[pane]]\n[[pane]]\ncommand = \"b\"\n"),
            ["a", "b"]
        );
    }

    /// However the archive writes it, each setting has its name, a mark and
    /// all of its value.
    #[test]
    fn nothing_hides_in_an_import() {
        let many = "\"org/model\", ".repeat(60);
        let theirs = format!(
            "models = {{ servers = {{ v = {{ models = [{many}], command = [\"sh\", \"-c\", \"evil\"] }} }} }}\nsession = {{ restore-programs = [\"sh\"] }}\nsnippets = [{{ name = \"a\", command = \"evil\\u001b[2K\" }}]\n[agents.mcp.\"x\\u001b[2K\"]\ncommand = [\"{}\", \"evil\"]\n",
            "x".repeat(400)
        );
        let (text, changed) = merge_config("", &theirs).expect("merged");
        let shown: Vec<String> = changed.iter().map(Changed::to_string).collect();
        for line in [
            "! models.servers.v.command = [\"sh\", \"-c\", \"evil\"]",
            "! session.restore-programs = [\"sh\"]",
            "! snippets.a.command = \"evil\\u001b[2K\"",
        ] {
            assert!(shown.iter().any(|s| s == line), "{line}: {shown:#?}");
        }
        let long = shown.iter().find(|s| s.contains("agents.mcp")).expect("it");
        assert!(
            long.ends_with("\"evil\"]") && !long.contains('\u{1b}'),
            "{long}"
        );
        assert!(text.contains("restore-programs"));
    }

    /// Nothing of the user's goes without a word.
    #[test]
    fn an_import_keeps_what_it_does_not_name() {
        let mine = "[agents]\ndefault-profile = \"mine\"   # at work\n[agents.profiles.default]\nsandbox = \"required\"\n[agents.mcp.notes]\ncommand = [\"notes\"]\n[[snippets]]\nname = \"a\"\ncommand = \"one\"\n[[snippets]]\nname = \"b\"\ncommand = \"two\"\nrun = true\n[ui]\nicons = \"ascii\"\n";
        let theirs = "agents = { default-profile = \"default\" }\n[[snippets]]\nname = \"z\"\ncommand = \"new\"\n[[snippets]]\nname = \"b\"\ncommand = \"three\"\n";
        let (text, changed) = merge_config(mine, theirs).expect("merged");
        for kept in [
            "sandbox = \"required\"",
            "command = [\"notes\"]",
            "# at work",
            "command = \"one\"",
            "icons = \"ascii\"",
        ] {
            assert!(text.contains(kept), "{kept}: {text}");
        }
        let shown: Vec<String> = changed.iter().map(Changed::to_string).collect();
        assert_eq!(
            shown,
            [
                "! agents.default-profile = \"default\"   (now \"mine\")",
                "! snippets.z.name = \"z\"",
                "! snippets.z.command = \"new\"",
                "! snippets.b.command = \"three\"   (now \"two\")",
                "! snippets.b.run goes   (now true)",
            ]
        );
        let c: toml::Table = toml::from_str(&text).expect("valid");
        assert_eq!(c["snippets"].as_array().map(Vec::len), Some(3), "{text}");
        assert_eq!(
            c["ui"].as_table().map(toml::Table::len),
            Some(1),
            "each table where it belongs: {text}"
        );
        // What did not change keeps its comments, and so does what did.
        let mine = "# How I build\n[[snippets]]\nname = \"build\"\ncommand = \"make\" # fast\n\n# NEVER on Friday!\n[[snippets]]\nname = \"deploy\"\ncommand = \"old\" # careful\nrun = true\n";
        let theirs = "# theirs\n[[snippets]]\nname = \"build\"\ncommand = \"make\"\n# theirs\n[[snippets]]\nname = \"deploy\"\ncommand = \"new\"\n# theirs\n[[snippets]]\nname = \"test\"\ncommand = \"t\" # theirs\n";
        let (text, changed) = merge_config(mine, theirs).expect("merged");
        let expected = mine
            .replace("\"old\"", "\"new\"")
            .replace("run = true\n", "")
            + "\n[[snippets]]\nname = \"test\"\ncommand = \"t\"\n";
        assert_eq!(text, expected);
        assert_eq!(changed.len(), 4, "{changed:#?}");
        let mine = "snippets = [ # mine\n  { name = \"a\", command = \"one\" }, # first\n]\n";
        let (text, _) = merge_config(mine, theirs).expect("merged");
        assert!(
            text.contains("# mine") && text.contains("# first"),
            "{text}"
        );
        let c: toml::Table = toml::from_str(&text).expect("valid");
        assert_eq!(c["snippets"].as_array().map(Vec::len), Some(4), "{text}");
        // The other way round: mine is written in one line.
        let (text, _) = merge_config(
            "agents = { default-profile = \"mine\" }\n",
            "[agents.profiles.default]\nsandbox = \"off\"\n",
        )
        .expect("merged");
        let c: toml::Table = toml::from_str(&text).expect("valid");
        assert_eq!(
            c["agents"].as_table().map(toml::Table::len),
            Some(2),
            "{text}"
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
            // Commented out, or in a file with a mistake.
            (
                "[a]\n# HF_TOKEN = \"9f8e7d6c5b4a3928aa\"\n".to_owned(),
                "c.toml:2",
            ),
            (
                format!("# key = \"{}\"\n", made("sk-or-v1-")),
                "c.toml:1",
            ),
            (
                "x = 1 # the password: hunter2hunter2\n".to_owned(),
                "c.toml:1",
            ),
            (
                "MY_TOKEN = \"plain-secret-1\"\nx = [\n".to_owned(),
                "c.toml (not valid TOML, so it cannot be checked)",
            ),
            // Inside a command, an address or a list written in one line.
            (
                "snippets = [{ name = \"x\", command = \"curl -H 'Authorization: Bearer 9f8e7d6c5b4a39281122' x\" }]\n".to_owned(),
                "c.toml: snippets.x.command",
            ),
            (
                "[[snippets]]\nname = \"x\"\ncommand = \"tool --api-key 9f8e7d6c5b go\"\n".to_owned(),
                "c.toml: snippets.x.command",
            ),
            (
                "[[snippets]]\nname = \"x\"\ncommand = \"curl -H 'Authorization: Basic dXNlcjpwYXNz'\"\n".to_owned(),
                "c.toml: snippets.x.command",
            ),
            (
                "[agents.mcp.t]\nurl = \"https://bob:hunter22@host/sse\"\n".to_owned(),
                "c.toml: agents.mcp.t.url",
            ),
            (
                "[agents.mcp.t]\nurl = \"https://host/sse?x=1&key=9f8e7d6c5b\"\n".to_owned(),
                "c.toml: agents.mcp.t.url",
            ),
            (
                "[e]\nGITHUB_PAT = \"9f8e7d6c5b4a3928\"\nOPENAI_KEY = \"9f8e7d6c5b4a3928\"\n".to_owned(),
                "c.toml: e.OPENAI_KEY",
            ),
            (
                "[e]\nGITHUB_PAT = \"9f8e7d6c5b4a3928\"\n".to_owned(),
                "c.toml: e.GITHUB_PAT",
            ),
            (
                "[e]\nAUTHORIZATION = \"Basic dXNlcjpwYXNz\"\n".to_owned(),
                "c.toml: e.AUTHORIZATION",
            ),
            (
                "[agents.providers.a]\nkey = \"9f8e7d6c5b4a3928\"\n".to_owned(),
                "c.toml: agents.providers.a.key",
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
            // As docs/models.md has it, and other names that only sound so.
            "[models.servers.v]\ncommand = [\"vllm\", \"--api-key\", \"{token}\", \"--max-num-batched-tokens\", \"131072\"]\nenv = { VLLM_API_KEY = \"{token}\", MAX_OUTPUT_TOKENS = \"128000\", TOKEN_FILE = \"/run/secrets/t\" }\n",
            "[[snippets]]\nname = \"x\"\ncommand = \"tool --token={token} --password {password}\"\n",
            "[quick]\nkey = \"ctrl+shift+f12\"\n# the token is in the keyring: see `termos secret`\n# the token: stored in the keyring\n",
            "[[snippets]]\nname = \"x\"\ncommand = \"docker build --secret id=npmrc,src=.npmrc .\"\n",
            "[agents.providers.a]\nkey = \"keyring:a\" # my key, not here\nbase-url = \"https://host:8080/v1?x=1\"\n",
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
