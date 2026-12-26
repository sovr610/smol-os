// SPDX-License-Identifier: GPL-3.0-or-later
//! What a project can build, run and test (ARCHITECTURE.md §10), from the
//! files in its folder (D-134):
//!
//! 1. `[tasks]` in a `termos.toml` there;
//! 2. the names in mise's settings, a justfile and a Makefile;
//! 3. every script of a `package.json` or `deno.json`;
//! 4. what the language's own tools do (`cargo test`).
//!
//! A name found twice is the earlier one's. The files are read, never run:
//! asking `make` or `mise` for their tasks would run the project's code.
//! So names that a file makes up as it runs are not listed.
//!
//! The nearest folder up from where you are that has a project file is
//! the project. Commands run in a shell (`sh -c`, `cmd /C` on Windows) in
//! that folder, inside a TermOS pane, where mise's shims make the
//! project's tool versions current.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::Value;

/// What a task is for, by its name alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Build,
    Run,
    Test,
    Lint,
    Check,
    Format,
}

impl Kind {
    /// The names, the usual one first.
    fn names(self) -> &'static [&'static str] {
        match self {
            Self::Build => &["build", "compile"],
            Self::Run => &["run", "start", "dev", "serve"],
            Self::Test => &["test", "tests"],
            Self::Lint => &["lint", "clippy"],
            Self::Check => &["check", "typecheck", "type-check"],
            Self::Format => &["format", "fmt"],
        }
    }

    pub fn of(name: &str) -> Option<Self> {
        [
            Self::Build,
            Self::Run,
            Self::Test,
            Self::Lint,
            Self::Check,
            Self::Format,
        ]
        .into_iter()
        .find(|k| k.names().contains(&name))
    }
}

/// One thing a project can do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Task {
    /// For a shell.
    pub command: String,
    /// The file it is from, or that says what kind of project it is.
    pub from: String,
}

/// Whether `command` takes only arguments after it, as `cargo test NAME`
/// does. After others a word can name one more thing to run (`make test
/// deploy`, `./gradlew test publish`, `dotnet build -t:Publish`), so those
/// are allowed as they are. (An option of these here can start a program as
/// well, `go test -exec`; so can any test the agent writes.)
pub fn takes_arguments(command: &str) -> bool {
    const KNOWN: &[&[&str]] = &[
        &["cargo", "build"],
        &["cargo", "check"],
        &["cargo", "clippy"],
        &["cargo", "fmt"],
        &["cargo", "nextest", "run"],
        &["cargo", "test"],
        &["go", "build"],
        &["go", "test"],
        &["go", "vet"],
        &["pytest"],
        &["python", "-m", "pytest"],
        &["python", "-m", "unittest"],
        &["python3", "-m", "pytest"],
        &["python3", "-m", "unittest"],
        &["deno", "check"],
        &["deno", "fmt"],
        &["deno", "lint"],
        &["deno", "test"],
        &["bun", "test"],
    ];
    let mut words: Vec<&str> = command.split_whitespace().collect();
    let sets = |w: &str| {
        w.split_once('=').is_some_and(|(n, _)| {
            !n.is_empty() && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
    };
    while words.first().is_some_and(|w| sets(w)) {
        words.remove(0);
    }
    if matches!(words.get(..2), Some(["uv" | "poetry", "run"])) {
        words.drain(..2);
    }
    KNOWN.iter().any(|k| words.starts_with(k))
}

/// A project and its tasks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Project {
    pub root: PathBuf,
    /// What it was recognised as (`cargo`, `go`, `npm`, `make`, …), or
    /// `custom`.
    pub kind: &'static str,
    pub tasks: BTreeMap<String, Task>,
    /// What there is that TermOS does not list, for the user.
    pub notes: Vec<String>,
}

impl Project {
    /// The task called `name`; for `build`, `run`, `test`, `lint`, `check`
    /// and `format` also one with another usual name (`dev`, `fmt`).
    pub fn task(&self, name: &str) -> Option<(&str, &Task)> {
        let named = |n: &str| self.tasks.get_key_value(n).map(|(k, t)| (k.as_str(), t));
        named(name).or_else(|| {
            let names = Kind::of(name)?.names();
            (names[0] == name).then_some(())?;
            names.iter().find_map(|n| named(n))
        })
    }
}

/// The most of a file read, and of names taken from it.
const MAX_FILE: u64 = 1024 * 1024;
const MAX_TASKS: usize = 500;

fn read(file: &Path) -> Option<String> {
    use std::io::Read as _;
    let mut text = Vec::new();
    std::fs::File::open(file)
        .ok()
        .filter(|f| f.metadata().is_ok_and(|m| m.is_file()))?
        .take(MAX_FILE)
        .read_to_end(&mut text)
        .ok()?;
    Some(String::from_utf8_lossy(&text).into_owned())
}

/// The first of `names` that is a file in `dir`, with its text.
fn first_file(dir: &Path, names: &[&'static str]) -> Option<(&'static str, String)> {
    names
        .iter()
        .find_map(|n| read(&dir.join(n)).map(|t| (*n, t)))
}

fn exists(dir: &Path, name: &str) -> bool {
    dir.join(name).exists()
}

fn any_with_ext(dir: &Path, ext: &str) -> bool {
    std::fs::read_dir(dir).is_ok_and(|rd| {
        rd.flatten()
            .any(|e| e.path().extension().is_some_and(|x| x == ext))
    })
}

/// A name that needs no quotes in a shell and is no option.
fn plain(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-.:/".contains(c))
}

// ---------------------------------------------------------------- files

/// The targets a Makefile names: those declared `.PHONY`, and others whose
/// name is no file's (`is_file`). Rules for patterns, and names made with
/// variables, are left out.
pub fn make_targets(text: &str, is_file: impl Fn(&str) -> bool) -> Vec<String> {
    let mut phony = BTreeSet::new();
    let mut found = Vec::new();
    let mut in_define = false;
    let joined = text.replace("\\\r\n", " ").replace("\\\n", " ");
    for line in joined.lines() {
        let word = line.split_whitespace().next().unwrap_or("");
        if in_define {
            in_define = word != "endef";
            continue;
        }
        if word == "define" {
            in_define = true;
            continue;
        }
        // A recipe's line, or a comment.
        if line.starts_with(['\t', '#']) {
            continue;
        }
        let Some((names, rest)) = line.split_once(':') else {
            continue;
        };
        // `x := 1`, `x ::= 1`; `x = a:b`, `x ?= a:b`.
        if rest.trim_start_matches(':').starts_with('=') || names.contains(['=', '#', '$', '%']) {
            continue;
        }
        if names.trim() == ".PHONY" {
            let to = rest.split('#').next().unwrap_or(rest);
            phony.extend(to.split_whitespace().map(str::to_owned));
            continue;
        }
        for n in names.split_whitespace() {
            if plain(n) && !n.contains(':') && !found.iter().any(|f| f == n) {
                found.push(n.to_owned());
            }
        }
    }
    found.retain(|n| phony.contains(n) || (!n.contains(['.', '/']) && !is_file(n)));
    found.truncate(MAX_TASKS);
    found
}

/// The recipes a justfile names that can be run without arguments. Private
/// ones (`_x`, `[private]`) are left out, as `just --list` does.
pub fn just_recipes(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut private = false;
    let mut systems: Vec<String> = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() || line.starts_with([' ', '\t', '#', '}', ')']) {
            continue;
        }
        if line.starts_with('[') {
            for a in just_attributes(line) {
                private |= a == "private";
                if SYSTEMS.contains(&a.as_str()) {
                    systems.push(a);
                }
            }
            continue;
        }
        // For one of these systems, over all lines of attributes.
        let elsewhere = !systems.is_empty()
            && !systems
                .iter()
                .any(|s| s == std::env::consts::OS || (s == "unix" && cfg!(unix)));
        systems.clear();
        let was_private = std::mem::take(&mut private) || elsewhere;
        let line = line.strip_prefix('@').unwrap_or(line);
        let end = line
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
            .unwrap_or(line.len());
        let (name, rest) = line.split_at(end);
        if name.is_empty() || name.starts_with('_') || !plain(name) || was_private {
            continue;
        }
        if runs_without_arguments(rest) && !out.iter().any(|n| n == name) {
            out.push(name.to_owned());
        }
    }
    out.truncate(MAX_TASKS);
    out
}

/// The attributes with which just limits a recipe to systems.
const SYSTEMS: &[&str] = &[
    "linux",
    "macos",
    "windows",
    "unix",
    "openbsd",
    "freebsd",
    "netbsd",
    "dragonfly",
    "android",
];

/// `[linux, no-cd]  # comment` → `linux`, `no-cd`. Not what is quoted, as in
/// `[doc("private")]`.
fn just_attributes(line: &str) -> Vec<String> {
    let mut out = vec![String::new()];
    let mut quote = None;
    let mut depth = 0u32;
    for c in line.chars().skip(1) {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => continue,
            (None, '"' | '\'' | '`') => quote = Some(c),
            (None, '(') => depth += 1,
            (None, ')') => depth = depth.saturating_sub(1),
            (None, ']') if depth == 0 => break,
            (None, ',') if depth == 0 => {
                out.push(String::new());
                continue;
            }
            _ => {}
        }
        if let Some(last) = out.last_mut() {
            last.push(c);
        }
    }
    out.iter().map(|a| a.trim().to_owned()).collect()
}

/// Whether `rest`, after a recipe's name, is its parameters and a colon,
/// and every parameter has a default (or is `*x`). Not `:=`, a setting.
fn runs_without_arguments(rest: &str) -> bool {
    // The parameters end at the first colon outside quotes and brackets.
    let mut quote = None;
    let mut depth = 0u32;
    let mut end = None;
    for (i, c) in rest.char_indices() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'' | '`') => quote = Some(c),
            (None, '(') => depth += 1,
            (None, ')') => depth = depth.saturating_sub(1),
            (None, ':') if depth == 0 => {
                end = Some(i);
                break;
            }
            _ => {}
        }
    }
    let Some(end) = end else { return false };
    if rest[end + 1..].starts_with('=') {
        return false;
    }
    // Each parameter by itself: a default can have spaces in its quotes.
    let mut params: Vec<String> = vec![String::new()];
    let mut quote = None;
    let mut depth = 0u32;
    for c in rest[..end].chars() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'' | '`') => quote = Some(c),
            (None, '(') => depth += 1,
            (None, ')') => depth = depth.saturating_sub(1),
            (None, c) if c.is_whitespace() && depth == 0 => {
                params.push(String::new());
                continue;
            }
            _ => {}
        }
        if let Some(p) = params.last_mut() {
            p.push(c);
        }
    }
    params
        .iter()
        .filter(|p| !p.is_empty())
        .all(|p| p.starts_with('*') || p.contains('='))
}

/// `[tasks]` in mise's settings, without the hidden ones; `None` when it
/// cannot be read.
pub fn mise_tasks(text: &str) -> Option<Vec<String>> {
    let table: toml::Table = toml::from_str(text).ok()?;
    let mut out: Vec<String> = table
        .get("tasks")
        .and_then(toml::Value::as_table)
        .into_iter()
        .flatten()
        .filter(|(_, v)| {
            !v.get("hide")
                .and_then(toml::Value::as_bool)
                .unwrap_or(false)
        })
        .map(|(k, _)| k.clone())
        .filter(|k| plain(k))
        .collect();
    out.truncate(MAX_TASKS);
    Some(out)
}

const MISE_FILES: &[&str] = &[
    "mise.toml",
    ".mise.toml",
    "mise/config.toml",
    ".mise/config.toml",
    ".config/mise.toml",
    ".config/mise/config.toml",
];

const MAKEFILES: &[&str] = &["GNUmakefile", "makefile", "Makefile"];
const JUSTFILES: &[&str] = &["justfile", "Justfile", ".justfile"];
const DENO_FILES: &[&str] = &["deno.json", "deno.jsonc"];

/// The files that name tasks, in the folder of their project.
/// [`LANGUAGE_FILES`] only say what kind of project it is.
pub(crate) fn naming_files() -> impl Iterator<Item = &'static str> {
    [termos_core::project::FILE, "package.json"]
        .into_iter()
        .chain([DENO_FILES, MAKEFILES, JUSTFILES, MISE_FILES].concat())
}

/// Where mise looks for tasks that are scripts of their own.
const MISE_FOLDERS: &[&str] = &[
    "mise-tasks",
    ".mise-tasks",
    "mise/tasks",
    ".mise/tasks",
    ".config/mise/tasks",
];

/// JSON with comments and commas at the end, as `deno.jsonc` has them.
pub fn jsonc(text: &str) -> Option<Value> {
    if let Ok(v) = serde_json::from_str(text) {
        return Some(v);
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut in_string = false;
    while let Some(c) = chars.next() {
        if in_string {
            out.push(c);
            match c {
                '\\' => out.extend(chars.next()),
                '"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match (c, chars.peek()) {
            ('/', Some('/')) => {
                while chars.peek().is_some_and(|c| *c != '\n') {
                    chars.next();
                }
            }
            ('/', Some('*')) => {
                chars.next();
                let mut before = ' ';
                for c in chars.by_ref() {
                    if before == '*' && c == '/' {
                        break;
                    }
                    before = c;
                }
                out.push(' ');
            }
            (']' | '}', _) => {
                // The comma before it, if any.
                let end = out.trim_end().len();
                if out[..end].ends_with(',') {
                    out.truncate(end - 1);
                }
                out.push(c);
            }
            _ => {
                in_string = c == '"';
                out.push(c);
            }
        }
    }
    serde_json::from_str(&out).ok()
}

/// The names in `v[key]`, an object, with their text (`""` for one that is
/// not a string).
fn names_in(v: &Value, key: &str) -> Vec<(String, String)> {
    v.get(key)
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter(|(k, _)| plain(k))
        .map(|(k, v)| (k.clone(), v.as_str().unwrap_or("").to_owned()))
        .take(MAX_TASKS)
        .collect()
}

/// The scripts of a package.json that somebody would run: not those the
/// package manager runs by itself, nor the test that `npm init` writes.
fn package_scripts(v: &Value) -> Vec<String> {
    const BY_ITSELF: &[&str] = &[
        "prepare",
        "install",
        "preinstall",
        "postinstall",
        "prepublish",
        "prepublishOnly",
        "publish",
        "postpublish",
        "prepack",
        "postpack",
        "dependencies",
    ];
    let all = names_in(v, "scripts");
    let is_hook = |name: &str| {
        ["pre", "post"]
            .iter()
            .filter_map(|p| name.strip_prefix(p))
            .any(|of| all.iter().any(|(n, _)| n == of))
    };
    all.iter()
        .filter(|(n, _)| !BY_ITSELF.contains(&n.as_str()) && !is_hook(n))
        .filter(|(n, text)| !(n == "test" && text.contains("no test specified")))
        .map(|(n, _)| n.clone())
        .collect()
}

/// The package manager of the package in `dir`: the one package.json names,
/// else the lock file's, which may be further up in a workspace.
fn package_manager(dir: &Path, package: &Value) -> &'static str {
    const KNOWN: &[&str] = &["npm", "pnpm", "yarn", "bun"];
    let named = package
        .get("packageManager")
        .and_then(Value::as_str)
        .and_then(|p| p.split('@').next())
        .and_then(|p| KNOWN.iter().find(|k| **k == p));
    if let Some(k) = named {
        return k;
    }
    for d in dir.ancestors() {
        for (lock, manager) in [
            ("pnpm-lock.yaml", "pnpm"),
            ("yarn.lock", "yarn"),
            ("bun.lock", "bun"),
            ("bun.lockb", "bun"),
            ("package-lock.json", "npm"),
            ("npm-shrinkwrap.json", "npm"),
        ] {
            if exists(d, lock) {
                return manager;
            }
        }
        if exists(d, ".git") {
            break;
        }
    }
    // Not installed yet: its scripts may say.
    if names_in(package, "scripts")
        .iter()
        .any(|(_, t)| t.split_whitespace().next() == Some("bun"))
    {
        return "bun";
    }
    "npm"
}

/// Whether a Python project uses pytest: it depends on it, or sets it up.
fn uses_pytest(dir: &Path) -> bool {
    if exists(dir, "pytest.ini") || exists(dir, "conftest.py") || exists(dir, "tests/conftest.py") {
        return true;
    }
    let is_pytest = |requirement: &str| {
        let name = requirement
            .trim()
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.'))
            .next()
            .unwrap_or("");
        name.eq_ignore_ascii_case("pytest")
    };
    // Any list or table of requirements, wherever the tool keeps them:
    // `project.dependencies`, `dependency-groups`, `tool.poetry.group.…`.
    fn listed(v: &toml::Value, is: &dyn Fn(&str) -> bool) -> bool {
        match v {
            toml::Value::Array(a) => a.iter().any(|v| v.as_str().is_some_and(is)),
            toml::Value::Table(t) => t.iter().any(|(k, v)| is(k) || listed(v, is)),
            _ => false,
        }
    }
    let project = read(&dir.join("pyproject.toml"))
        .and_then(|t| toml::from_str::<toml::Table>(&t).ok())
        .unwrap_or_default();
    let in_project = ["project", "dependency-groups", "tool"]
        .iter()
        .filter_map(|k| project.get(*k))
        .any(|v| listed(v, &is_pytest));
    in_project
        || ["setup.cfg", "tox.ini"].iter().any(|f| {
            read(&dir.join(f))
                .is_some_and(|t| t.contains("[tool:pytest]") || t.contains("[pytest]"))
        })
        || [
            "requirements.txt",
            "requirements-dev.txt",
            "requirements/dev.txt",
            "dev-requirements.txt",
        ]
        .iter()
        .filter_map(|f| read(&dir.join(f)))
        .any(|t| t.lines().any(is_pytest))
}

/// `project(NAME …)` in a CMakeLists.txt.
fn cmake_project(dir: &Path) -> Option<String> {
    let text = read(&dir.join("CMakeLists.txt"))?;
    let start = text.find("project(")? + "project(".len();
    let rest = &text[start..];
    let name: String = rest
        .trim_start()
        .chars()
        .take_while(|c| !c.is_whitespace() && *c != ')')
        .collect();
    (!name.is_empty()).then_some(name)
}

// ---------------------------------------------------------------- languages

type Tasks = BTreeMap<String, Task>;

fn tasks<N: AsRef<str>>(from: &str, pairs: impl IntoIterator<Item = (N, String)>) -> Tasks {
    pairs
        .into_iter()
        .map(|(name, command)| {
            (
                name.as_ref().to_owned(),
                Task {
                    command,
                    from: from.to_owned(),
                },
            )
        })
        .collect()
}

/// The files by which [`language`] tells the test command, but for the ones
/// it knows by their ending.
pub(crate) const LANGUAGE_FILES: &[&str] = &[
    "Cargo.toml",
    "go.mod",
    "pyproject.toml",
    "setup.py",
    "requirements.txt",
    "main.py",
    "uv.lock",
    "poetry.lock",
    "pytest.ini",
    "conftest.py",
    "tests/conftest.py",
    "setup.cfg",
    "tox.ini",
    "requirements-dev.txt",
    "requirements/dev.txt",
    "dev-requirements.txt",
    "CMakeLists.txt",
    "build.gradle",
    "build.gradle.kts",
    "settings.gradle",
    "settings.gradle.kts",
    "gradlew",
    "pom.xml",
    "mvnw",
    "build.zig",
    "main.sh",
];

/// The language of the project in `dir`, and what its tools do.
fn language(dir: &Path) -> Option<(&'static str, Tasks)> {
    let s = |x: &str| x.to_owned();
    let windows = cfg!(windows);
    let known = |kind, from: &str, pairs: &[(&str, String)]| {
        Some((
            kind,
            tasks(from, pairs.iter().map(|(n, c)| (*n, c.clone()))),
        ))
    };
    if exists(dir, "Cargo.toml") {
        return known(
            "cargo",
            "Cargo.toml",
            &[
                ("build", s("cargo build")),
                ("run", s("cargo run")),
                ("test", s("cargo test")),
            ],
        );
    }
    if exists(dir, "go.mod") {
        return known(
            "go",
            "go.mod",
            &[
                ("build", s("go build ./...")),
                ("run", s("go run .")),
                ("test", s("go test ./...")),
            ],
        );
    }
    if let Some(file) = ["pyproject.toml", "setup.py", "requirements.txt", "main.py"]
        .into_iter()
        .find(|f| exists(dir, f))
    {
        let (uv, poetry) = (exists(dir, "uv.lock"), exists(dir, "poetry.lock"));
        let python = if windows { "python" } else { "python3" };
        let (run, python) = if uv {
            ("uv run ", "python")
        } else if poetry {
            ("poetry run ", "python")
        } else {
            ("", python)
        };
        let test = match (uses_pytest(dir), run) {
            (true, "") => format!("{python} -m pytest"),
            (true, run) => format!("{run}pytest"),
            (false, run) => format!("{run}{python} -m unittest"),
        };
        let mut t = vec![("test", test)];
        if exists(dir, "main.py") {
            t.push(("run", format!("{run}{python} main.py")));
        }
        return known("python", file, &t);
    }
    if exists(dir, "CMakeLists.txt") {
        let mut t = vec![
            ("build", s("cmake -S . -B build && cmake --build build")),
            ("test", s("ctest --test-dir build")),
        ];
        if let Some(name) = cmake_project(dir).filter(|n| plain(n)) {
            let exe = if windows {
                format!("build\\Debug\\{name}.exe")
            } else {
                format!("./build/{name}")
            };
            t.push((
                "run",
                format!("cmake -S . -B build && cmake --build build && {exe}"),
            ));
        }
        return known("cmake", "CMakeLists.txt", &t);
    }
    for ext in ["csproj", "sln"] {
        if any_with_ext(dir, ext) {
            return known(
                "dotnet",
                &format!("*.{ext}"),
                &[
                    ("build", s("dotnet build")),
                    ("run", s("dotnet run")),
                    ("test", s("dotnet test")),
                ],
            );
        }
    }
    if let Some(file) = [
        "build.gradle",
        "build.gradle.kts",
        "settings.gradle",
        "settings.gradle.kts",
    ]
    .into_iter()
    .find(|f| exists(dir, f))
    {
        let g = match (exists(dir, "gradlew"), windows) {
            (true, true) => "gradlew.bat",
            (true, false) => "./gradlew",
            (false, _) => "gradle",
        };
        return known(
            "gradle",
            file,
            &[
                ("build", format!("{g} build")),
                ("run", format!("{g} run")),
                ("test", format!("{g} test")),
            ],
        );
    }
    if exists(dir, "pom.xml") {
        let m = match (exists(dir, "mvnw"), windows) {
            (true, true) => "mvnw.cmd",
            (true, false) => "./mvnw",
            (false, _) => "mvn",
        };
        return known(
            "maven",
            "pom.xml",
            &[
                ("build", format!("{m} -q package")),
                ("test", format!("{m} -q test")),
            ],
        );
    }
    if exists(dir, "build.zig") {
        return known(
            "zig",
            "build.zig",
            &[
                ("build", s("zig build")),
                ("run", s("zig build run")),
                ("test", s("zig build test")),
            ],
        );
    }
    if exists(dir, "Main.java") {
        return known(
            "java",
            "Main.java",
            &[
                ("build", s("javac -d out Main.java")),
                ("run", s("java Main.java")),
            ],
        );
    }
    if exists(dir, "main.kt") {
        let build = s("kotlinc main.kt -include-runtime -d main.jar");
        return known(
            "kotlin",
            "main.kt",
            &[
                ("build", build.clone()),
                ("run", format!("{build} && java -jar main.jar")),
            ],
        );
    }
    if exists(dir, "main.lua") {
        return known("lua", "main.lua", &[("run", s("lua main.lua"))]);
    }
    if exists(dir, "main.sh") {
        return known(
            "shell",
            "main.sh",
            &[("run", s("sh main.sh")), ("test", s("shellcheck main.sh"))],
        );
    }
    None
}

/// The scripts of a package.json or deno.json in `dir`.
struct Scripts {
    /// What runs them.
    kind: &'static str,
    file: &'static str,
    tasks: Tasks,
    /// Its own test runner (Bun's and Deno's), for a project that has no
    /// `test` otherwise.
    runner: Option<&'static str>,
}

fn scripts(dir: &Path) -> Vec<Scripts> {
    let mut out = Vec::new();
    if let Some(text) = read(&dir.join("package.json")) {
        let v: Value = serde_json::from_str(&text).unwrap_or_default();
        let kind = package_manager(dir, &v);
        let names = package_scripts(&v);
        out.push(Scripts {
            kind,
            file: "package.json",
            tasks: tasks(
                "package.json",
                names
                    .into_iter()
                    .map(|n| (n.clone(), format!("{kind} run {n}"))),
            ),
            runner: (kind == "bun").then_some("bun test"),
        });
    }
    if let Some((file, text)) = first_file(dir, DENO_FILES) {
        let v = jsonc(&text).unwrap_or_default();
        let names = names_in(&v, "tasks");
        out.push(Scripts {
            kind: "deno",
            file,
            tasks: tasks(
                file,
                names
                    .into_iter()
                    .map(|(n, _)| (n.clone(), format!("deno task {n}"))),
            ),
            runner: Some("deno test"),
        });
    }
    out
}

/// What `dir` is, if it is a project TermOS knows, without its
/// `termos.toml`.
pub fn detect_here(dir: &Path) -> Option<Project> {
    let mut notes = Vec::new();
    let mut project = language(dir);
    let by_scripts = project.is_none();
    let scripts = scripts(dir);
    // The one that wins is added last.
    let mut add = |kind: &'static str, more: Tasks| {
        project
            .get_or_insert_with(|| (kind, Tasks::new()))
            .1
            .extend(more);
    };
    if by_scripts {
        for s in &scripts {
            if let Some(runner) = s.runner {
                add(s.kind, tasks(s.file, [("test", runner.to_owned())]));
            }
        }
    }
    for s in scripts {
        add(s.kind, s.tasks);
    }
    if let Some((file, text)) = first_file(dir, MAKEFILES) {
        let names = make_targets(&text, |n| exists(dir, n));
        add(
            "make",
            tasks(file, names.iter().map(|n| (n, format!("make {n}")))),
        );
    }
    if let Some((file, text)) = first_file(dir, JUSTFILES) {
        let names = just_recipes(&text);
        add(
            "just",
            tasks(file, names.iter().map(|n| (n, format!("just {n}")))),
        );
    }
    for file in MISE_FILES.iter().rev() {
        let Some(text) = read(&dir.join(file)) else {
            continue;
        };
        match mise_tasks(&text) {
            // Only tool versions: no project by itself.
            Some(names) if names.is_empty() => {}
            Some(names) => add(
                "mise",
                tasks(file, names.iter().map(|n| (n, format!("mise run {n}")))),
            ),
            None => notes.push(format!("{file} cannot be read")),
        }
    }
    if let Some(folder) = MISE_FOLDERS.iter().find(|f| dir.join(f).is_dir()) {
        notes.push(format!(
            "The scripts in {folder} are tasks for mise, which TermOS does not list: `mise tasks` does."
        ));
    }
    let (kind, tasks) = project?;
    Some(Project {
        root: dir.to_owned(),
        kind,
        tasks,
        notes,
    })
}

/// `[tasks]` from a `termos.toml` in `dir`; `None` when it has none (it can
/// be there for its layouts only).
pub fn custom_tasks(dir: &Path) -> Result<Option<Tasks>, String> {
    let path = dir.join("termos.toml");
    let text = match termos_core::project::read(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        // [`find_as`] says so.
        Err(e) if termos_core::project::is_refused(&e) => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let table: toml::Table =
        toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    let Some(listed) = table.get("tasks") else {
        return Ok(None);
    };
    let listed = listed
        .as_table()
        .ok_or_else(|| format!("{}: [tasks] must be a table", path.display()))?;
    let mut out = Vec::new();
    for (k, v) in listed {
        let cmd = v
            .as_str()
            .ok_or_else(|| format!("{}: tasks.{k} must be a command (a string)", path.display()))?;
        out.push((k, cmd.to_owned()));
    }
    Ok(Some(tasks("termos.toml", out)))
}

/// The project around `start`: the nearest folder up that is one.
pub fn find(start: &Path) -> Result<Option<Project>, String> {
    find_as(start, true)
}

/// [`find`], with only the tasks TermOS works out itself unless the
/// repository is trusted: `[tasks]` in its `termos.toml` are its own
/// commands (D-131).
pub fn find_as(start: &Path, trusted: bool) -> Result<Option<Project>, String> {
    // Not from above its repository, where the question about its commands
    // does not look (D-135).
    let files = termos_core::project::files(start);
    for d in termos_core::project::folders(start) {
        let file = d.join(termos_core::project::FILE);
        let counts = trusted && files.contains(&file);
        let custom = if counts { custom_tasks(&d)? } else { None };
        let refused = counts
            .then(|| termos_core::project::read(&file).err())
            .flatten()
            .filter(termos_core::project::is_refused);
        let detected = detect_here(&d);
        if custom.is_none() && detected.is_none() {
            continue;
        }
        let mut p = detected.unwrap_or_else(|| Project {
            root: d,
            kind: "custom",
            tasks: Tasks::new(),
            notes: Vec::new(),
        });
        p.tasks.extend(custom.into_iter().flatten());
        if let Some(e) = refused {
            p.notes.push(format!("{} is not used: {e}", file.display()));
        }
        return Ok(Some(p));
    }
    Ok(None)
}

/// The shell command line to run `command`: (program, args).
pub fn shell(command: &str) -> (String, Vec<String>) {
    if cfg!(windows) {
        ("cmd".to_owned(), vec!["/C".to_owned(), command.to_owned()])
    } else {
        (
            "/bin/sh".to_owned(),
            vec!["-c".to_owned(), command.to_owned()],
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        for (name, text) in files {
            let p = dir.path().join(name);
            std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
            std::fs::write(p, text).expect("write");
        }
        dir
    }

    /// Layouts alone do not make a folder a project (D-135).
    #[test]
    fn a_termos_toml_without_tasks_does_not_hide_the_project() {
        let d = project(&[
            ("Cargo.toml", ""),
            ("web/termos.toml", "[layout.web]\n[[layout.web.pane]]\n"),
        ]);
        let p = find(&d.path().join("web")).expect("ok").expect("a project");
        assert_eq!((p.kind, p.root.as_path()), ("cargo", d.path()));
        assert!(p.tasks.contains_key("test"));
    }

    #[test]
    fn scripts_are_listed_beside_another_language() {
        let (kind, tasks) = found(&[
            ("Cargo.toml", ""),
            (
                "package.json",
                r#"{"scripts": {"dev": "vite", "test": "vitest"}}"#,
            ),
        ]);
        assert_eq!(kind, "cargo");
        assert_eq!(
            tasks,
            [
                "build: cargo build",
                "dev: npm run dev",
                "run: cargo run",
                "test: npm run test"
            ]
        );
        // A script for its styles does not take a project's tests away.
        let (kind, tasks) = found(&[
            ("pyproject.toml", "[tool.pytest.ini_options]\n"),
            ("uv.lock", ""),
            ("package.json", r#"{"scripts": {"css": "tailwind"}}"#),
        ]);
        assert_eq!(kind, "python");
        assert_eq!(tasks, ["css: npm run css", "test: uv run pytest"]);
    }

    /// Bun's and Deno's own test runners count only in projects of theirs.
    #[test]
    fn a_test_runner_does_not_replace_another_languages() {
        let test = |files: &[(&str, &str)]| {
            let tasks = found(files).1;
            tasks.iter().find(|t| t.starts_with("test: ")).cloned()
        };
        let deno = ("deno.json", r#"{"fmt": {"lineWidth": 100}}"#);
        let css = ("package.json", r#"{"scripts": {"css": "tailwind"}}"#);
        for (files, expected) in [
            (vec![("Cargo.toml", ""), deno], "test: cargo test"),
            (vec![("go.mod", "module x"), deno], "test: go test ./..."),
            (
                vec![
                    ("pyproject.toml", "[tool.pytest.ini_options]\n"),
                    ("bun.lock", ""),
                    css,
                ],
                "test: pytest",
            ),
            (vec![deno], "test: deno test"),
            (vec![("bun.lock", ""), css], "test: bun test"),
            (
                vec![deno, ("package.json", r#"{"scripts": {"test": "vitest"}}"#)],
                "test: npm run test",
            ),
        ] {
            let got = test(&files).unwrap_or_default();
            assert!(
                got.ends_with(&expected["test: ".len()..]),
                "{files:?}: {got}"
            );
        }
    }

    #[test]
    fn just_attributes_limit_and_hide() {
        let other = if cfg!(target_os = "openbsd") {
            "freebsd"
        } else {
            "openbsd"
        };
        let here = std::env::consts::OS;
        let text = format!(
            "[{other}]\n[{here}]\ntest:\n\n[{other}]\nonly-there:\n\n\
             [private]  # internal\nhidden:\n\n[doc(\"a, private ] one\"), no-cd]\nshown:\n"
        );
        assert_eq!(just_recipes(&text), ["test", "shown"]);
    }

    /// `name: command`, each on a line.
    fn found(files: &[(&str, &str)]) -> (&'static str, Vec<String>) {
        let d = project(files);
        let p = find(d.path()).expect("ok").expect("a project");
        assert_eq!(p.root, d.path());
        let tasks = p
            .tasks
            .iter()
            .map(|(n, t)| format!("{n}: {}", t.command))
            .collect();
        (p.kind, tasks)
    }

    #[test]
    fn languages_are_recognised_from_their_files() {
        let d = project(&[("Cargo.toml", ""), ("src/main.rs", "")]);
        let p = find(&d.path().join("src")).expect("ok").expect("a project");
        assert_eq!((p.kind, p.root.as_path()), ("cargo", d.path()));
        assert_eq!(p.tasks["test"].command, "cargo test");
        assert_eq!(p.tasks["test"].from, "Cargo.toml");

        let d = project(&[(
            "CMakeLists.txt",
            "cmake_minimum_required(VERSION 3.16)\nproject(hello C)\n",
        )]);
        let p = find(d.path()).expect("ok").expect("cmake");
        assert!(p.tasks["run"].command.ends_with(if cfg!(windows) {
            "hello.exe"
        } else {
            "./build/hello"
        }));
        assert_eq!(found(&[("app.csproj", "")]).0, "dotnet");

        let d = project(&[("notes.txt", ""), ("mise.toml", "[tools]\nnode = \"22\"\n")]);
        // Nothing here (the temporary folder's parents are not projects).
        let found = find(d.path()).expect("ok");
        assert!(found.is_none_or(|p| !p.root.starts_with(d.path())));
    }

    #[test]
    fn package_scripts_are_real_and_run_with_their_manager() {
        const PACKAGE: &str = r#"{"scripts": {"build": "tsc", "prebuild": "x", "dev": "vite",
            "test": "vitest", "prepare": "husky", "lint:fix": "eslint --fix", "a b": "x"}}"#;
        for (lock, manager) in [
            ("package-lock.json", "npm"),
            ("pnpm-lock.yaml", "pnpm"),
            ("yarn.lock", "yarn"),
            ("bun.lock", "bun"),
        ] {
            let (kind, tasks) = found(&[("package.json", PACKAGE), (lock, "")]);
            assert_eq!(kind, manager);
            let expected: Vec<String> = ["build", "dev", "lint:fix", "test"]
                .iter()
                .map(|n| format!("{n}: {manager} run {n}"))
                .collect();
            assert_eq!(tasks, expected);
        }
        // Named by the package, whatever lock files are there.
        let (kind, _) = found(&[
            ("package.json", r#"{"packageManager": "pnpm@9.1.0"}"#),
            ("yarn.lock", ""),
        ]);
        assert_eq!(kind, "pnpm");
        // No script that does not exist; not what `npm init` writes.
        let (kind, tasks) = found(&[(
            "package.json",
            r#"{"scripts": {"test": "echo \"Error: no test specified\" && exit 1"}}"#,
        )]);
        assert_eq!((kind, tasks.len()), ("npm", 0));
        // A package in a workspace, whose lock file is at the top.
        let d = project(&[
            (".git/HEAD", ""),
            ("pnpm-lock.yaml", ""),
            ("packages/web/package.json", PACKAGE),
        ]);
        let p = find(&d.path().join("packages/web"))
            .expect("ok")
            .expect("web");
        assert_eq!(p.kind, "pnpm");
        // `run` is what there is for it.
        assert_eq!(p.task("run").map(|(n, _)| n), Some("dev"));
        assert!(p.task("format").is_none());
        // Bun, not installed yet.
        let (kind, tasks) = found(&[(
            "package.json",
            r#"{"scripts": {"start": "bun run index.ts"}}"#,
        )]);
        assert_eq!(kind, "bun");
        assert_eq!(tasks, ["start: bun run start", "test: bun test"]);
        let (kind, tasks) = found(&[(
            "deno.jsonc",
            "{ // comment\n \"tasks\": {\"start\": \"deno run /* x */ main.ts\",},\n}",
        )]);
        assert_eq!(kind, "deno");
        assert_eq!(tasks, ["start: deno task start", "test: deno test"]);
    }

    #[test]
    fn python_tests_run_with_what_the_project_uses() {
        let python = if cfg!(windows) { "python" } else { "python3" };
        let test = |files: &[(&str, &str)]| {
            let (kind, tasks) = found(files);
            assert_eq!(kind, "python");
            tasks
                .iter()
                .find_map(|t| t.strip_prefix("test: ").map(str::to_owned))
                .expect("a test task")
        };
        assert_eq!(test(&[("main.py", "")]), format!("{python} -m unittest"));
        for (file, text) in [
            (
                "pyproject.toml",
                "[project]\ndependencies = [\"pytest>=8\"]\n",
            ),
            (
                "pyproject.toml",
                "[dependency-groups]\ndev = [\"ruff\", \"pytest\"]\n",
            ),
            (
                "pyproject.toml",
                "[tool.pytest.ini_options]\naddopts = \"-q\"\n",
            ),
            (
                "pyproject.toml",
                "[tool.poetry.group.dev.dependencies]\npytest = \"^8\"\n",
            ),
            ("requirements.txt", "requests\npytest==8.1\n"),
        ] {
            assert_eq!(
                test(&[(file, text)]),
                format!("{python} -m pytest"),
                "{text}"
            );
        }
        // A plugin alone is not pytest itself.
        assert_eq!(
            test(&[("requirements.txt", "pytest-like-thing\n")]),
            format!("{python} -m unittest")
        );
        let uv = [("pyproject.toml", ""), ("uv.lock", ""), ("conftest.py", "")];
        assert_eq!(test(&uv), "uv run pytest");
        assert_eq!(test(&uv[..2]), "uv run python -m unittest");
    }

    const MAKEFILE: &str = "\
# comment: not a target
CC := gcc
OUT ?= a:b
export X = 1
.PHONY: all test clean \\
    build
all: build
build: main.o ## Build it
\tcc -o app: main.o
%.o: %.c
\tcc -c $<
main.o: main.c
$(OUT): x
test:: build
\t./run-tests
test: FLAGS = -v
docs lint: ; @echo hi
define HELP
usage: make x
endef
src/gen.c: gen.py
data:
\tcurl x
";

    #[test]
    fn makefiles_and_justfiles_are_read_not_run() {
        // `data` is a folder here, and not declared: `make data` does
        // nothing.
        let targets = make_targets(MAKEFILE, |n| n == "data" || n == "build");
        assert_eq!(targets, ["all", "build", "test", "docs", "lint"]);

        let recipes = just_recipes(
            "set shell := [\"bash\", \"-c\"]\nversion := \"1:2\"\nalias b := build\n\n# Build\nbuild target='a: b' *args: deps\n    cargo build\n\
             @quiet:\n    echo x\ndeploy env:\n    ./deploy {{env}}\n_hidden:\n    x\n[private]\nsecret:\n    x\n\
             [windows, linux, macos]\n[doc(\"not private\")]\ntest filter=(\"x\" + \"y:z\"): build\n    cargo test\nmany +files:\n    x\n",
        );
        assert_eq!(recipes, ["build", "quiet", "test"]);

        assert_eq!(
            mise_tasks(
                "[tools]\nnode = \"22\"\n[tasks]\nlint = \"eslint .\"\n[tasks.build]\nrun = [\"a\", \"b\"]\n\
                 [tasks.\"ci:all\"]\ndepends = [\"x\"]\n[tasks.x]\nhide = true\n"
            ),
            Some(vec!["build".into(), "ci:all".into(), "lint".into()])
        );
        assert_eq!(mise_tasks("[tasks\n"), None);
    }

    #[test]
    fn names_from_several_files_combine() {
        // Only a Makefile: a project too.
        let (kind, tasks) = found(&[("Makefile", "test:\n\t./t\n")]);
        assert_eq!(
            (kind, &*tasks),
            ("make", &["test: make test".to_owned()][..])
        );
        // Beside a language it adds, and its names win; then just, mise and
        // termos.toml.
        let files = [
            ("Cargo.toml", ""),
            ("Makefile", "test:\ninstall:\nlint:\nfmt:\n"),
            ("justfile", "lint:\n  x\nfmt:\n  x\n"),
            ("mise.toml", "[tasks]\nfmt = \"x\"\nship = \"x\"\n"),
            ("termos.toml", "[tasks]\nship = \"./ship.sh\"\n"),
            ("mise-tasks/deploy", "#!/bin/sh\n"),
        ];
        let (kind, tasks) = found(&files);
        assert_eq!(kind, "cargo");
        assert_eq!(
            tasks,
            [
                "build: cargo build",
                "fmt: mise run fmt",
                "install: make install",
                "lint: just lint",
                "run: cargo run",
                "ship: ./ship.sh",
                "test: make test",
            ]
        );
        let d = project(&files);
        let p = find_as(d.path(), false).expect("ok").expect("a project");
        assert_eq!(p.tasks["ship"].command, "mise run ship", "not trusted");
        assert!(p.notes[0].contains("mise-tasks"), "{:?}", p.notes);
        assert_eq!(p.task("format").map(|(n, _)| n), Some("fmt"));
        // Words after these name more to run.
        for command in [
            "make test",
            "mise run fmt",
            "pnpm run test",
            "./gradlew test",
            "mvn -q test",
            "zig build test",
            "cmake --build build",
            "CI=1 make test",
            "./run-tests.sh",
        ] {
            assert!(!takes_arguments(command), "{command}");
        }
        for command in [
            "cargo test",
            "RUST_LOG=x cargo test --all",
            "uv run pytest",
            "uv run python -m unittest",
            "bun test",
        ] {
            assert!(takes_arguments(command), "{command}");
        }
    }

    #[test]
    fn termos_toml_overrides_and_adds() {
        let d = project(&[
            ("go.mod", "module x\n"),
            (
                "termos.toml",
                "[tasks]\ntest = \"go test -race ./...\"\nlint = \"go vet ./...\"\n",
            ),
        ]);
        let p = find(d.path()).expect("ok").expect("a project");
        assert_eq!(p.kind, "go");
        assert_eq!(p.tasks["test"].command, "go test -race ./...");
        assert_eq!(p.tasks["lint"].command, "go vet ./...");
        assert_eq!(p.tasks["build"].command, "go build ./...");
        // Only termos.toml: a custom project.
        let (kind, tasks) = found(&[("termos.toml", "[tasks]\nbuild = \"make\"\n")]);
        assert_eq!((kind, tasks[0].as_str()), ("custom", "build: make"));
        // Mistakes are reported.
        let d = project(&[("termos.toml", "[tasks]\nbuild = 3\n")]);
        assert!(find(d.path()).is_err_and(|e| e.contains("tasks.build")));
    }
}
