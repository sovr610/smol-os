// SPDX-License-Identifier: GPL-3.0-or-later
//! The order a review shows files in (D-139): the code that changed most
//! first, then tests, then documents; lock and generated files last,
//! folded into one row.
//!
//! What a file is, is told by its name, and by `linguist-generated` in the
//! repository's `.gitattributes`.

/// What a file is, in the order they are read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    Code,
    Test,
    Doc,
    /// A lock file or generated: written by a program.
    Made,
}

/// Lock files, by their exact names.
const LOCKS: &[&str] = &[
    ".terraform.lock.hcl",
    "cabal.project.freeze",
    "cargo.lock",
    "cartfile.resolved",
    "chart.lock",
    "composer.lock",
    "conan.lock",
    "deno.lock",
    "flake.lock",
    "gemfile.lock",
    "go.sum",
    "go.work.sum",
    "gradle.lockfile",
    "mise.lock",
    "mix.lock",
    "module.bazel.lock",
    "npm-shrinkwrap.json",
    "package-lock.json",
    "package.resolved",
    "packages.lock.json",
    "pdm.lock",
    "pipfile.lock",
    "pixi.lock",
    "pnpm-lock.yaml",
    "podfile.lock",
    "poetry.lock",
    "pubspec.lock",
    "rebar.lock",
    "renv.lock",
    "stack.yaml.lock",
    "uv.lock",
    "yarn.lock",
    "bun.lock",
    "bun.lockb",
];

/// Ends of names that generators give.
const GENERATED: &[&str] = &[
    ".min.js",
    ".min.css",
    ".js.map",
    ".css.map",
    ".pb.go",
    ".pb.cc",
    ".pb.h",
    "_pb2.py",
    "_pb2.pyi",
    "_pb2_grpc.py",
    ".g.dart",
    ".freezed.dart",
];

/// Folders whose files are tests.
const TEST_FOLDERS: &[&str] = &[
    "test",
    "tests",
    "__tests__",
    "__snapshots__",
    "spec",
    "specs",
    "testdata",
    "e2e",
];

/// Ends of documents' names.
const DOCS: &[&str] = &[
    ".md",
    ".mdx",
    ".markdown",
    ".rst",
    ".adoc",
    ".asciidoc",
    ".org",
];

/// What the file at `path` is; `generated`: the repository says so.
pub fn kind(path: &str, generated: bool) -> Kind {
    let lower = path.to_ascii_lowercase();
    let (folder, name) = lower.rsplit_once('/').unwrap_or(("", &lower));
    if generated || LOCKS.contains(&name) || GENERATED.iter().any(|g| name.ends_with(g)) {
        return Kind::Made;
    }
    if DOCS.iter().any(|d| name.ends_with(d)) {
        return Kind::Doc;
    }
    let stem = name.split('.').next().unwrap_or(name);
    let test = folder.split('/').any(|f| TEST_FOLDERS.contains(&f))
        || name.ends_with(".snap")
        || name == "conftest.py"
        || stem.starts_with("test_")
        || ["_test", "_tests", "_spec", "-test", "-spec"]
            .iter()
            .any(|e| stem.ends_with(e))
        || [".test.", ".tests.", ".spec."].iter().any(|m| name.contains(m))
        // `LoginTest.java`: lowercase, `latest.txt` would be one.
        || path
            .rsplit('/')
            .next()
            .and_then(|n| n.split('.').next())
            .is_some_and(|s| s.ends_with("Test") || s.ends_with("Tests"));
    if test {
        return Kind::Test;
    }
    let plain = matches!(
        stem,
        "readme" | "changelog" | "license" | "licence" | "copying" | "authors" | "contributing"
    );
    if plain && (!name.contains('.') || name.ends_with(".txt")) {
        return Kind::Doc;
    }
    Kind::Code
}

/// Whether `text` names the file at `path`: its path, its name, or a
/// folder it is in, each as a word of its own.
pub fn mentions(text: &str, path: &str) -> bool {
    let word = |c: char| c.is_alphanumeric() || matches!(c, '_' | '-');
    // Ends of words around `what`: a path may go on to its left (the whole
    // path, or from the top), never to its right.
    let found = |what: &str, folder: bool| {
        text.match_indices(what).any(|(i, _)| {
            let before = text[..i].chars().next_back();
            let mut after = text[i + what.len()..].chars();
            let next = after.next();
            let ends = match next {
                Some(c) if word(c) => false,
                // `login.rs.` ends a sentence, `login.rs.bak` does not.
                Some('.') => !after.next().is_some_and(word) && !folder,
                Some('/' | '*') if folder => false,
                _ => true,
            };
            let starts = before.is_none_or(|c| !word(c) && c != '.');
            ends && starts
        })
    };
    let name = path.rsplit('/').next().unwrap_or(path);
    if found(path, false) || found(name, false) {
        return true;
    }
    // `src/auth/`, for all in it.
    path.match_indices('/')
        .any(|(i, _)| found(&path[..=i], true))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_are_told_apart_by_name() {
        for (path, k) in [
            ("src/login.rs", Kind::Code),
            ("Makefile", Kind::Code),
            ("package.json", Kind::Code),
            ("requirements.txt", Kind::Code),
            ("src/latest.rs", Kind::Code),
            ("src/contest.py", Kind::Code),
            ("src/testing.rs", Kind::Code),
            ("docs/conf.py", Kind::Code),
            ("tests/login.rs", Kind::Test),
            ("crates/a/tests/common/mod.rs", Kind::Test),
            ("web/login.test.tsx", Kind::Test),
            ("web/login.spec.ts", Kind::Test),
            ("pkg/login_test.go", Kind::Test),
            ("test_login.py", Kind::Test),
            ("app/LoginTest.java", Kind::Test),
            ("src/snapshots/a.snap", Kind::Test),
            ("README.md", Kind::Doc),
            ("README", Kind::Doc),
            ("LICENSE", Kind::Doc),
            ("docs/guide.rst", Kind::Doc),
            ("tests/README.md", Kind::Doc),
            ("Cargo.lock", Kind::Made),
            ("web/package-lock.json", Kind::Made),
            ("go.sum", Kind::Made),
            ("dist/app.min.js", Kind::Made),
            ("api/user.pb.go", Kind::Made),
        ] {
            assert_eq!(kind(path, false), k, "{path}");
        }
        assert_eq!(kind("src/schema.rs", true), Kind::Made);
    }

    #[test]
    fn what_a_message_names() {
        let said = "I changed `src/login.rs` and notes.md. See also docs/, and /p/web/app.tsx:12.";
        for path in ["src/login.rs", "notes.md", "docs/guide/a.md", "web/app.tsx"] {
            assert!(mentions(said, path), "{path}");
        }
        for path in ["src/main.rs", "login.r", "gin.rs", "notes.md.bak", "s.md"] {
            assert!(!mentions(said, path), "{path}");
        }
        // The start of another path is not the folder.
        assert!(!mentions("in src/login.rs", "src/main.rs"));
        assert!(!mentions("all of old-docs/", "docs/a.md"));
        assert!(!mentions("xlogin.rs", "login.rs"));
        assert!(!mentions("", "a"));
        // The same name elsewhere is taken as named: it is the shorter way
        // to say it.
        assert!(mentions("fixed mod.rs", "src/a/mod.rs"));
        assert!(mentions("ändern: größe.rs", "größe.rs"));
    }
}
