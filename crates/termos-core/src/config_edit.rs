// SPDX-License-Identifier: GPL-3.0-or-later
//! Changing `config.toml` from a window (the Sound and Displays pages,
//! D-128): the file is edited in place with `toml_edit`, so the user's
//! comments and layout stay; the result is checked as a config before it
//! is written, and written atomically. The caller then asks the desktop
//! to reload (`config.reload`).

use std::path::Path;

use toml_edit::{DocumentMut, Item, Table, Value};

/// `config` with `edit` applied (a missing file is empty).
pub fn edit(config: &Path, edit: impl FnOnce(&mut DocumentMut)) -> Result<(), String> {
    let text = match std::fs::read_to_string(config) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("cannot read {}: {e}", config.display())),
    };
    let mut doc: DocumentMut = text
        .parse()
        .map_err(|e| format!("{}: {e}", config.display()))?;
    edit(&mut doc);
    let new = doc.to_string();
    // Never write a file TermOS would refuse.
    crate::config::Config::parse(&new, config).map_err(|e| format!("not saved: {e}"))?;
    if let Some(dir) = config.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("cannot save: {e}"))?;
    }
    // Where it is a link, what it leads to is written.
    let file = std::fs::canonicalize(config).unwrap_or_else(|_| config.to_owned());
    let tmp = file.with_extension("toml.tmp");
    std::fs::write(&tmp, new)
        .and_then(|()| std::fs::rename(&tmp, &file))
        .map_err(|e| format!("cannot save {}: {e}", config.display()))
}

/// The table `name` in `parent`, made if missing. One in another one is
/// `table(table(doc, "agents"), "providers")`.
pub fn table<'a>(parent: &'a mut Table, name: &str) -> &'a mut Table {
    // `sound = { … }`: what is in it stays.
    if let Some((mut key, item)) = parent.get_key_value_mut(name)
        && !item.is_table()
    {
        key.fmt();
        let short = std::mem::take(item).into_table();
        *item = Item::Table(short.unwrap_or_default());
    }
    let item = parent.entry(name).or_insert_with(|| {
        let mut new = Table::new();
        // Without a line of its own where it only holds other tables.
        new.set_implicit(true);
        Item::Table(new)
    });
    item.as_table_mut().expect("made one above")
}

/// Sets `key`. The comments above it and behind the old value stay
/// (`Table::insert` would drop the first with the old key).
pub fn set(table: &mut Table, key: &str, value: impl Into<Value>) {
    let mut new = value.into();
    let Some(old) = table.get_mut(key) else {
        table.insert(key, Item::Value(new));
        return;
    };
    if let Some(old) = old.as_value() {
        *new.decor_mut() = old.decor().clone();
    }
    *old = Item::Value(new);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits_keep_comments_and_refuse_bad_configs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("config.toml");
        std::fs::write(&file, "# mine\nmouse = true\n").expect("write");
        edit(&file, |d| {
            table(d, "sound").insert("device", toml_edit::value("HDMI"));
        })
        .expect("saved");
        let text = std::fs::read_to_string(&file).expect("read");
        assert!(text.starts_with("# mine\nmouse = true\n"), "{text}");
        assert!(text.contains("[sound]\ndevice = \"HDMI\""), "{text}");
        let err = edit(&file, |d| {
            table(d, "sound").insert("loudness", toml_edit::value(11));
        })
        .expect_err("unknown key");
        assert!(err.starts_with("not saved"), "{err}");
        assert_eq!(std::fs::read_to_string(&file).expect("read"), text);
        // A missing file is made.
        let new = dir.path().join("sub").join("config.toml");
        edit(&new, |d| {
            table(d, "bluetooth").insert("enabled", toml_edit::value(false));
        })
        .expect("saved");
        assert!(new.exists());
    }

    #[test]
    fn a_new_value_keeps_the_comments() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("config.toml");
        let text = "# all\n\n[agents]\n# why\nundo = true # mine\nhistory = false\n";
        std::fs::write(&file, text).expect("write");
        edit(&file, |d| {
            set(table(d, "agents"), "undo", false);
            set(table(d, "agents"), "undo-days", 3);
        })
        .expect("saved");
        assert_eq!(
            std::fs::read_to_string(&file).expect("read"),
            "# all\n\n[agents]\n# why\nundo = false # mine\nhistory = false\nundo-days = 3\n"
        );
    }

    /// `[agents.providers.lab]`, and what the user wrote in short form.
    #[test]
    fn a_table_in_a_table_is_made_and_nothing_there_is_lost() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("config.toml");
        let add = |d: &mut DocumentMut| {
            let lab = table(table(table(d, "agents"), "providers"), "lab");
            lab.insert("kind", toml_edit::value("local"));
        };
        edit(&file, add).expect("saved");
        let text = std::fs::read_to_string(&file).expect("read");
        assert_eq!(text, "[agents.providers.lab]\nkind = \"local\"\n");
        for before in [
            "agents = { history = false, providers = { old = { kind = \"local\" } } }\n",
            "[agents]\nhistory = false\nproviders.old.kind = \"local\"\n",
            "[agents]\nhistory = false\n[agents.providers]\nold = { kind = \"local\" }\n",
        ] {
            std::fs::write(&file, before).expect("write");
            edit(&file, add).expect("saved");
            let text = std::fs::read_to_string(&file).expect("read");
            let config = crate::config::Config::parse(&text, &file).expect("a config");
            let names: Vec<&String> = config.agents.providers.keys().collect();
            assert_eq!(names, ["lab", "old"], "{text}");
            assert!(!config.agents.history, "{text}");
            assert!(text.starts_with("[agents]\nhistory = false\n"), "{text}");
        }
    }

    /// Many keep it with their other settings, and link to it.
    #[cfg(unix)]
    #[test]
    fn a_link_to_the_config_stays_one() {
        let dir = tempfile::tempdir().expect("tempdir");
        let real = dir.path().join("dotfiles.toml");
        let link = dir.path().join("config.toml");
        std::fs::write(&real, "mouse = true\n").expect("write");
        std::os::unix::fs::symlink(&real, &link).expect("symlink");
        edit(&link, |d| {
            d.insert("mouse", toml_edit::value(false));
        })
        .expect("saved");
        assert!(link.is_symlink());
        assert_eq!(
            std::fs::read_to_string(&real).expect("read"),
            "mouse = false\n"
        );
    }
}
