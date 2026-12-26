// SPDX-License-Identifier: GPL-3.0-or-later
//! Whether the checks are still those of an earlier commit: an agent can
//! change the check instead of the code, also with a commit of its own.

use std::path::Path;

use super::{Checks, Step, find};
use crate::checkout::{self, Checkout};
use crate::{tasks, worktrees};

/// The steps that `commit` names in another way than the files in `at` do
/// now, or not at all. For a script in a `package.json` its scripts count,
/// not only its name.
pub fn changed_since<C: Checkout + ?Sized>(at: &C, commit: &str, steps: &[Step]) -> Vec<String> {
    if commit.is_empty() {
        return Vec::new();
    }
    let blob = |file: &str| blob(at, commit, file);
    let then = |s: &Step| {
        // Where `makefile` opens a `Makefile`, git still knows it by its own
        // name.
        const SPELLED: &[&str] = &["Makefile", "makefile", "justfile", "Justfile"];
        let others = SPELLED
            .iter()
            .filter(|n| n.eq_ignore_ascii_case(&s.from) && **n != s.from);
        std::iter::once(&s.from.as_str())
            .chain(others)
            .find_map(|n| blob(&s.dir.join(n).to_string_lossy().replace('\\', "/")))
    };
    let now = |s: &Step| {
        let file = at.path().join(&s.dir).join(&s.from);
        termos_core::project::read_inside(at.path(), &file, MAX_FILE)
    };
    let says = |s: &Step, text: Option<String>| text.map(|t| definition(&s.from, &s.name, &t));
    steps
        .iter()
        .filter(|s| says(s, then(s)) != says(s, now(s)))
        .map(|s| s.name.clone())
        .collect()
}

/// The text of `file` in `commit`.
fn blob<C: Checkout + ?Sized>(at: &C, commit: &str, file: &str) -> Option<String> {
    let (bytes, cut) = checkout::run_look(
        at.look().ok()?.0,
        &["cat-file", "blob", &format!("{commit}:{file}")],
        Some(MAX_FILE),
    )
    .ok()?;
    (!cut).then(|| String::from_utf8_lossy(&bytes).into_owned())
}

/// The checks that a file of the project named in `commit`, and no file or
/// another one does now, in `now`: without the project's own `lint` nothing
/// is wrong with a `Makefile` that is gone, and the language's own tests can
/// stand where the project's stood. Also those with another command of the
/// language's: without its `pytest.ini` a project's tests run with unittest,
/// which does not find them all. `project`, a folder in the checkout, and
/// `trusted` as for [`find`].
///
/// Not a build: it is a check only for want of others.
pub fn gone_since<C: Checkout + ?Sized>(
    at: &C,
    commit: &str,
    project: &Path,
    trusted: bool,
    now: &Checks,
) -> Vec<String> {
    if commit.is_empty() {
        return Vec::new();
    }
    // The project can have been nearer then: everything in it that made it
    // one is gone.
    let root = tasks::find_as(&at.path().join(project), trusted);
    let root = root.ok().flatten().map(|p| worktrees::canonical(&p.root));
    let top = worktrees::canonical(at.path());
    let nearest = root.as_ref().and_then(|r| r.strip_prefix(&top).ok());
    let nearest = nearest.unwrap_or(Path::new(""));
    // For those that the project names itself, [`changed_since`] looks at what
    // stands there.
    let own = |s: &Step| tasks::naming_files().any(|n| n.eq_ignore_ascii_case(&s.from));
    let same = |a: &Step, b: &Step| {
        (&a.name, &a.dir) == (&b.name, &b.dir)
            && a.from.eq_ignore_ascii_case(&b.from)
            && (a.command == b.command || own(a))
    };
    for dir in project.ancestors() {
        let then = checks_in(at, commit, dir, trusted);
        if !then.is_empty() {
            return then
                .into_iter()
                .filter(|t| !now.all().any(|s| same(s, t)))
                .map(|t| t.name)
                .collect();
        }
        if dir == nearest {
            break;
        }
    }
    Vec::new()
}

/// The checks that the files named in `commit` in the folder `dir` of the
/// checkout.
fn checks_in<C: Checkout + ?Sized>(at: &C, commit: &str, dir: &Path, trusted: bool) -> Vec<Step> {
    // A target of make's with the name of a folder that is there is none.
    const FOLDERS: &[&str] = &[
        "check",
        "lint",
        "clippy",
        "test",
        "tests",
        "typecheck",
        "type-check",
    ];
    let full = |name: &str| dir.join(name).to_string_lossy().replace('\\', "/");
    let known = || tasks::naming_files().chain(tasks::LANGUAGE_FILES.iter().copied());
    let paths: Vec<String> = known().chain(FOLDERS.iter().copied()).map(full).collect();
    let mut args = vec!["ls-tree", "-z", "--full-tree", "--name-only", commit, "--"];
    args.extend(paths.iter().map(String::as_str));
    let Ok(list) = checkout::look_text(at, &args) else {
        return Vec::new();
    };
    let there: Vec<&str> = list.split('\0').collect();
    let named = |n: &&str| there.contains(&full(n).as_str());
    let files: Vec<&str> = known().filter(|n| named(n)).collect();
    if files.is_empty() {
        return Vec::new();
    }
    // As they were, in a folder of their own.
    let Ok(copy) = checkout::private_temp("termos-checks-") else {
        return Vec::new();
    };
    for f in files {
        let to = copy.path().join(f);
        // Of one that is too large it counts that it is there.
        let text = blob(at, commit, &full(f)).unwrap_or_default();
        let _ = std::fs::create_dir_all(to.parent().unwrap_or(copy.path()));
        let _ = std::fs::write(&to, text);
    }
    for f in FOLDERS.iter().filter(|n| named(n)) {
        let _ = std::fs::create_dir(copy.path().join(f));
    }
    let found = find(copy.path(), Path::new(""), trusted);
    let mut steps: Vec<Step> = found.all().cloned().collect();
    steps.retain(|s| s.name != "build");
    for s in &mut steps {
        s.dir = dir.to_owned();
    }
    steps
}

/// The most of a file with tasks read.
const MAX_FILE: u64 = 1024 * 1024;

/// What `text`, a file called `from`, says about the task `name`: all that
/// can change what it runs, in the file itself.
fn definition(from: &str, name: &str, text: &str) -> String {
    let text = text.replace("\r\n", "\n");
    let table = |key: &str| {
        let t: toml::Table = toml::from_str(&text).ok()?;
        Some(t.get(key).map(toml::Value::to_string).unwrap_or_default())
    };
    let object = |key: &str| Some(tasks::jsonc(&text)?.get(key)?.to_string());
    let file = from.rsplit('/').next().unwrap_or(from);
    let found = match file {
        "package.json" => object("scripts"),
        "deno.json" | "deno.jsonc" => object("tasks"),
        "termos.toml" => toml::from_str::<toml::Table>(&text)
            .ok()
            .and_then(|t| Some(t.get("tasks")?.get(name)?.to_string())),
        f if f.ends_with(".toml") && from.contains("mise") => table("tasks"),
        f if ["makefile", "gnumakefile", "justfile", ".justfile"]
            .contains(&f.to_ascii_lowercase().as_str()) =>
        {
            None
        }
        // It only says what kind of project this is.
        _ => Some(String::new()),
    };
    found.unwrap_or(text)
}
