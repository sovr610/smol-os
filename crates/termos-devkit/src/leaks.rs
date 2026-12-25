// SPDX-License-Identifier: GPL-3.0-or-later
//! Credentials in the changes of a worktree (D-131).
//!
//! Agents work beside real keys, and the commits TermOS makes for them
//! skip the user's hooks, so a scanner there never sees them. Before such a
//! commit, a merge or a push, the lines it adds are searched for:
//! - the values in the project's `.env` files, read from the main checkout;
//! - private keys and providers' keys ([`termos_core::redact::credential`]).
//!
//! A finding names the file and line, never the value.

use std::path::Path;

use secrecy::{ExposeSecret as _, SecretString};
use termos_core::redact;

use crate::worktrees::{NO_INNER, Worktree, WorktreeError, git, merge_base};

/// A credential in an added line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Leak {
    pub file: String,
    pub line: u32,
    /// `an AWS access key`, `DATABASE_URL from .env`.
    pub what: String,
}

/// For a message: `src/a.rs:3 (an AWS access key), …`.
pub fn list(leaks: &[Leak]) -> String {
    const SHOWN: usize = 5;
    let mut out: Vec<String> = leaks
        .iter()
        .take(SHOWN)
        .map(|l| format!("{}:{} ({})", l.file, l.line, l.what))
        .collect();
    if leaks.len() > SHOWN {
        out.push(format!("and {} more", leaks.len() - SHOWN));
    }
    out.join(", ")
}

/// In what is staged.
pub fn staged(wt: &Worktree) -> Result<Vec<Leak>, WorktreeError> {
    search(wt, &["--cached"])
}

/// In what the branch's commits add to its base.
pub fn in_branch(wt: &Worktree) -> Result<Vec<Leak>, WorktreeError> {
    let base = merge_base(wt)?;
    search(wt, &[&base, "HEAD"])
}

fn search(wt: &Worktree, range: &[&str]) -> Result<Vec<Leak>, WorktreeError> {
    let mut args = vec![
        "-c",
        "core.quotePath=false",
        "diff",
        NO_INNER,
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--unified=0",
        "--dst-prefix=b/",
    ];
    args.extend(range);
    let diff = wt.git(&args)?;
    Ok(find(&diff, &env_values(&wt.repo)))
}

/// Credentials in the lines `diff` (`git diff -U0`) adds.
fn find(diff: &str, env: &[(String, SecretString)]) -> Vec<Leak> {
    let mut out = Vec::new();
    let mut file = String::new();
    let mut line = 0u32;
    // In a hunk, `+++` is an added line that starts with `++`.
    let mut left = 0u32;
    for l in diff.lines() {
        if left == 0 {
            if let Some(f) = l.strip_prefix("+++ ") {
                f.strip_prefix("b/").unwrap_or(f).clone_into(&mut file);
                continue;
            }
            if let Some((start, count)) = l.strip_prefix("@@ ").and_then(added_range) {
                line = start;
                left = count;
            }
            continue;
        }
        let Some(text) = l.strip_prefix('+') else {
            continue;
        };
        let known = env
            .iter()
            .find(|(_, v)| text.contains(v.expose_secret()))
            .map(|(name, _)| format!("{name} from .env"));
        if let Some(what) = known.or_else(|| redact::credential(text).map(str::to_owned)) {
            out.push(Leak {
                file: file.clone(),
                line,
                what,
            });
        }
        line += 1;
        left -= 1;
    }
    out
}

/// `-a,b +c,d @@` → (c, d).
fn added_range(s: &str) -> Option<(u32, u32)> {
    let plus = s.split(' ').find_map(|p| p.strip_prefix('+'))?;
    match plus.split_once(',') {
        Some((a, n)) => Some((a.parse().ok()?, n.parse().ok()?)),
        None => Some((plus.parse().ok()?, 1)),
    }
}

/// The secrets in the ignored `.env` files of the main checkout.
fn env_values(repo: &Path) -> Vec<(String, SecretString)> {
    let listed = git(
        repo,
        &[
            "ls-files",
            "-z",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
        ],
    )
    .unwrap_or_default();
    listed
        .split('\0')
        .filter(|p| {
            p.rsplit('/')
                .next()
                .is_some_and(|n| n == ".env" || n.starts_with(".env."))
        })
        .filter_map(|p| std::fs::read_to_string(repo.join(p)).ok())
        .flat_map(|text| parse_env(&text))
        .collect()
}

/// The values worth protecting in a `.env` file: long, not a placeholder,
/// and named like a secret or with a password in an address.
fn parse_env(text: &str) -> Vec<(String, SecretString)> {
    text.lines()
        .filter_map(|l| {
            let l = l.trim();
            let (name, value) = l.strip_prefix("export ").unwrap_or(l).split_once('=')?;
            let name = name.trim();
            if name.starts_with('#') {
                return None;
            }
            let value = value.trim();
            let value = ['"', '\'']
                .iter()
                .find_map(|q| value.strip_prefix(*q)?.split(*q).next())
                .unwrap_or_else(|| value.split(" #").next().unwrap_or(value).trim());
            let upper = name.to_ascii_uppercase();
            let named = [
                "KEY",
                "TOKEN",
                "SECRET",
                "PASS",
                "PWD",
                "CREDENTIAL",
                "AUTH",
                "DSN",
            ]
            .iter()
            .any(|p| upper.contains(p));
            let address = value.split_once("://").is_some_and(|(_, rest)| {
                rest.split('@')
                    .next()
                    .is_some_and(|u| u.contains(':') && rest.contains('@'))
            });
            (value.len() >= 12 && (named || address) && !redact::is_placeholder(value))
                .then(|| (name.to_owned(), SecretString::from(value.to_owned())))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_files_give_their_secrets_only() {
        let env = parse_env(
            "# API_KEY=commented-out-value\nPORT=3000\nNAME=a-long-ordinary-value\n\
             export API_KEY=\"q8w7e6r5t4y3u2\" # mine\nDB=postgres://me:hunter22@db/x\n\
             AUTH_TOKEN=your-token-goes-here\nSHORT_KEY=abc\nSITE=https://site.test/page\n",
        );
        let got: Vec<(&str, &str)> = env
            .iter()
            .map(|(n, v)| (n.as_str(), v.expose_secret()))
            .collect();
        assert_eq!(
            got,
            [
                ("API_KEY", "q8w7e6r5t4y3u2"),
                ("DB", "postgres://me:hunter22@db/x")
            ]
        );
    }

    #[test]
    fn added_lines_are_searched_and_the_value_never_shown() {
        let env = parse_env("API_KEY=q8w7e6r5t4y3u2");
        let diff = "diff --git a/x b/x\n--- a/x\n+++ b/dir/x y.rs\n@@ -3 +3,2 @@ fn a()\n\
                    -old = \"q8w7e6r5t4y3u2\"\n+ok\n+k = \"q8w7e6r5t4y3u2\"\n\
                    @@ -9,0 +11 @@\n+-----BEGIN PRIVATE KEY-----\n\
                    diff --git a/z b/z\n--- a/z\n+++ b/z\n@@ -0,0 +1 @@\n+++ b/fine\n";
        let leaks = find(diff, &env);
        assert_eq!(
            list(&leaks),
            "dir/x y.rs:4 (API_KEY from .env), dir/x y.rs:11 (a private key)"
        );
        assert!(!format!("{leaks:?}{}", WorktreeError::Secrets(leaks.clone())).contains("q8w7"));
    }
}
