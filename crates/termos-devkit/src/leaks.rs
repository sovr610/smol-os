// SPDX-License-Identifier: GPL-3.0-or-later
//! Credentials in the changes of a checkout (D-131).
//!
//! Agents work beside real keys, and the commits TermOS makes for them
//! skip the user's hooks, so a scanner there never sees them. Before such a
//! commit, a merge or a push, the lines it adds are searched, also those a
//! later commit takes out again (the history goes along), for:
//! - the values in the project's `.env` files, here and in the main
//!   checkout;
//! - private keys and providers' keys ([`termos_core::redact::credential`]).
//!
//! A finding names the file and line, never the value.

use std::path::Path;

use secrecy::{ExposeSecret as _, SecretString};
use termos_core::redact;

use crate::checkout::Checkout;
use crate::worktrees::{NO_INNER, Worktree, WorktreeError, git, merge_base};

/// A credential in an added line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Leak {
    pub file: String,
    pub line: u32,
    /// `an AWS access key`, `DATABASE_URL from .env`.
    pub what: String,
    /// Only in this commit: later ones took it out again.
    pub commit: Option<String>,
}

impl Leak {
    /// What, and where when it is only in the history.
    pub fn describe(&self) -> String {
        match &self.commit {
            None => self.what.clone(),
            Some(c) => format!("{}, in the history: commit {c}", self.what),
        }
    }
}

/// What to do about them, for a message.
pub fn advice(leaks: &[Leak]) -> &'static str {
    if leaks.iter().any(|l| l.commit.is_some()) {
        "take them out; those in the history go along with it, so rewrite those commits too (`git rebase -i`, or `git reset --soft` and one new commit)"
    } else {
        "take them out"
    }
}

/// For a message: `src/a.rs:3 (an AWS access key), …`.
pub fn list(leaks: &[Leak]) -> String {
    const SHOWN: usize = 5;
    let mut out: Vec<String> = leaks
        .iter()
        .take(SHOWN)
        .map(|l| format!("{}:{} ({})", l.file, l.line, l.describe()))
        .collect();
    if leaks.len() > SHOWN {
        out.push(format!("and {} more", leaks.len() - SHOWN));
    }
    out.join(", ")
}

/// Whether a file is likely to hold secrets, by its name: `.env`, a private
/// key. (An example of one, such as `.env.example`, is not.)
pub fn secret_name(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    if let Some(rest) = name.strip_prefix(".env") {
        let example = ["example", "sample", "template", "dist", "defaults"];
        return (rest.is_empty() || rest.starts_with('.'))
            && !rest.split('.').any(|p| example.contains(&p));
    }
    ["id_rsa", "id_dsa", "id_ecdsa", "id_ed25519"].contains(&name.as_str())
        || [".pem", ".key", ".p12", ".pfx", ".keystore", ".jks"]
            .iter()
            .any(|e| name.ends_with(e))
        || [".netrc", ".npmrc", ".pypirc", "credentials.json"].contains(&name.as_str())
}

/// In what is staged.
pub fn staged<C: Checkout + ?Sized>(wt: &C) -> Result<Vec<Leak>, WorktreeError> {
    search(wt, &["diff", "--cached"])
}

/// In what `to` adds to `from`; empty: to nothing.
pub fn between<C: Checkout + ?Sized>(
    at: &C,
    from: &str,
    to: &str,
) -> Result<Vec<Leak>, WorktreeError> {
    if from.is_empty() {
        search(at, &["show", "--format=", to])
    } else {
        search(at, &["diff", from, to])
    }
}

/// In what the branch's commits add to its base, each by itself: a merge
/// or a push takes the history along.
pub fn in_branch(wt: &Worktree) -> Result<Vec<Leak>, WorktreeError> {
    let base = merge_base(wt)?;
    let mut found = search(wt, &["diff", &base, "HEAD"])?;
    let range = format!("{base}..HEAD");
    for l in search(wt, &["log", "-p", "--format=%x00%h", &range])? {
        // There at the end too: named by its line there.
        if !found.iter().any(|f| f.file == l.file && f.what == l.what) {
            found.push(l);
        }
    }
    Ok(found)
}

/// `what`: `diff` or `log -p`, and what of.
fn search<C: Checkout + ?Sized>(wt: &C, what: &[&str]) -> Result<Vec<Leak>, WorktreeError> {
    let mut args = vec!["-c", "core.quotePath=false", what[0]];
    args.extend([
        NO_INNER,
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        // Also in files that `.gitattributes` calls binary.
        "--text",
        "--unified=0",
        "--dst-prefix=b/",
    ]);
    args.extend(&what[1..]);
    let diff = wt.git(&args)?;
    let mut known = env_values(wt.main());
    // A worktree has its own.
    if wt.path() != wt.main() {
        for v in env_values(wt.path()) {
            if !known
                .iter()
                .any(|k| k.1.expose_secret() == v.1.expose_secret())
            {
                known.push(v);
            }
        }
    }
    Ok(find(&diff, &known))
}

/// The names, files and lines found in `diff` with the text of a `.env`
/// file: what [`staged`] does with git's output, for the fuzzer.
#[doc(hidden)]
pub fn in_text(diff: &str, env: &str) -> Vec<Leak> {
    find(diff, &parse_env(env))
}

/// Credentials in the lines `diff` (`git diff -U0`) adds. A line `\0abc12`
/// between files names the commit of what follows.
fn find(diff: &str, env: &[(String, SecretString)]) -> Vec<Leak> {
    let mut out = Vec::new();
    let mut file = String::new();
    let mut commit = None;
    let mut line = 0u32;
    // In a hunk, `+++` is an added line that starts with `++`.
    let mut left = 0u32;
    for l in diff.lines() {
        if left == 0 {
            if let Some(f) = l.strip_prefix("+++ ") {
                // Git ends a name that has a space with a tab.
                let f = f.trim_end_matches('\t');
                f.strip_prefix("b/").unwrap_or(f).clone_into(&mut file);
                continue;
            }
            if let Some(c) = l.strip_prefix('\0') {
                commit = Some(c.to_owned());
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
        // A program can have a key's header in it, to look for one.
        let shape = || {
            (!text.contains('\0'))
                .then(|| redact::credential(text))
                .flatten()
        };
        if let Some(what) = known.or_else(|| shape().map(str::to_owned)) {
            out.push(Leak {
                file: file.clone(),
                line,
                what,
                commit: commit.clone(),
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

/// The secrets in the ignored `.env` files of a checkout.
pub(crate) fn env_values(repo: &Path) -> Vec<(String, SecretString)> {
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
            let secret = match value.split_once("://") {
                Some((_, rest)) => secret_address(name, rest),
                None => names_a_secret(name) && !is_path(value),
            };
            (value.len() >= 12 && secret && !redact::is_placeholder(value))
                .then(|| (name.to_owned(), SecretString::from(value.to_owned())))
        })
        .collect()
}

/// `API_KEY`, `PGPASSWORD`, `NEXTAUTH_SECRET`; not `NEXTAUTH_URL`,
/// `AUTHOR_NAME`, `KEYCLOAK_REALM`.
fn names_a_secret(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    let parts: Vec<&str> = upper.split(['_', '-', '.']).collect();
    let about = [
        "URL",
        "URI",
        "HOST",
        "REALM",
        "NAME",
        "PATH",
        "FILE",
        "DIR",
        "ID",
        "USER",
        "EMAIL",
        "ISSUER",
        "DOMAIN",
        "REGION",
        "TYPE",
        "ALGORITHM",
        "HEADER",
        "PREFIX",
    ];
    if parts.last().is_some_and(|l| about.contains(l)) {
        return false;
    }
    parts.iter().any(|p| {
        matches!(
            *p,
            "AUTH" | "PASS" | "PWD" | "KEYS" | "TOKENS" | "SECRETS" | "CREDENTIAL" | "CREDENTIALS"
        ) || ["KEY", "TOKEN", "SECRET", "PASSWORD", "PASSWD", "PASSPHRASE"]
            .iter()
            .any(|k| p.ends_with(k))
    })
}

/// `./key.json`, `~/.ssh/id`, `/etc/app/key.pem`; a random value can start
/// with a slash too, but has capitals or `+`.
fn is_path(value: &str) -> bool {
    ["./", "../", "~/"].iter().any(|p| value.starts_with(p))
        || (value.starts_with('/')
            && value
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "/._-".contains(c)))
}

/// Whether an address (without its `https://`) has a password in it, or is
/// a webhook, which works for whoever knows it. The ones on this computer
/// or between containers (`db:5432`) are in every example.
fn secret_address(name: &str, rest: &str) -> bool {
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let (user, host) = match authority.rsplit_once('@') {
        Some((u, h)) => (Some(u), h),
        None => (None, authority),
    };
    let host = host.rsplit_once(':').map_or(host, |(h, _)| h);
    let public = host.contains('.') && host != "127.0.0.1" && host != "0.0.0.0";
    let password = user
        .and_then(|u| u.split_once(':'))
        .is_some_and(|(_, p)| !p.is_empty());
    let webhook = name.to_ascii_uppercase().contains("WEBHOOK") && rest.len() > host.len() + 20;
    public && (password || webhook)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_of_secrets_are_known_by_name() {
        for yes in [
            ".env",
            "web/.env.local",
            "deploy/id_ed25519",
            "tls/server.key",
            "Cert.PEM",
        ] {
            assert!(secret_name(yes), "{yes}");
        }
        for no in [
            ".env.example",
            ".envrc",
            "src/environment.rs",
            "id_ed25519.pub",
            "keyboard.rs",
            ".env.local.sample",
        ] {
            assert!(!secret_name(no), "{no}");
        }
    }

    #[test]
    fn env_files_give_their_secrets_only() {
        let env = parse_env(
            "# API_KEY=commented-out-value\nPORT=3000\nNAME=a-long-ordinary-value\n\
             export API_KEY=\"q8w7e6r5t4y3u2\" # mine\nDB=postgres://me:hunter22@db.prod.test/x\n\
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
                ("DB", "postgres://me:hunter22@db.prod.test/x")
            ]
        );
    }

    #[test]
    fn ordinary_settings_are_no_secrets() {
        let names = |text: &str| {
            parse_env(text)
                .into_iter()
                .map(|(n, _)| n)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            names(
                "NEXTAUTH_URL=http://localhost:3000\nDATABASE_URL=postgres://postgres:postgres@localhost:5432/app\n\
                 QUEUE=amqp://guest:guest-guest@rabbit:5672\nGOOGLE_APPLICATION_CREDENTIALS=./service-account.json\n\
                 TLS_KEY=/etc/app/tls/server.key\nAUTHOR_NAME=Ada Lovelace-Byron\nKEYCLOAK_REALM=customer-portal\n\
                 SENTRY_DSN=https://0123abcd4567@o1.ingest.test/42\nKEY_ID=0123-4567-89ab-cdef\n"
            ),
            [""; 0]
        );
        assert_eq!(
            names(
                "PGPASSWORD=q8w7e6r5t4y3\nNEXTAUTH_SECRET=q8w7e6r5t4y3\nBASIC_AUTH=me:q8w7e6r5t4\n\
                 AWS_SECRET_ACCESS_KEY=/x7Pq+8w7e6r5t4y3u2i1\nREDIS_URL=redis://:q8w7e6@cache.prod.test:6379\n\
                 SLACK_WEBHOOK_URL=https://hooks.chat.test/services/T0/B0/q8w7e6r5t4y3\n"
            ),
            [
                "PGPASSWORD",
                "NEXTAUTH_SECRET",
                "BASIC_AUTH",
                "AWS_SECRET_ACCESS_KEY",
                "REDIS_URL",
                "SLACK_WEBHOOK_URL"
            ]
        );
    }

    #[test]
    fn neither_attributes_nor_history_hide_one() {
        use crate::worktrees::{NewWorktree, Repo, Store, commit_all, stage_all};
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("proj");
        std::fs::create_dir_all(&root).expect("mkdir");
        let g = |args: &[&str]| git(&root, args).expect("git");
        g(&["init", "-q", "-b", "main"]);
        g(&["config", "user.name", "Fixture"]);
        g(&["config", "user.email", "fixture@example.com"]);
        std::fs::write(root.join(".gitignore"), ".env\n").expect("write");
        std::fs::write(root.join(".env"), "API_KEY=q8w7e6r5t4y3u2\n").expect("write");
        g(&["add", "-A"]);
        g(&["commit", "-q", "-m", "1"]);
        let store = Store::new(
            &dir.path().join("data"),
            &termos_core::config::worktrees::WorktreesConfig::default(),
        );
        let repo = Repo::find(&root).expect("repo");
        let wt = store
            .create(&repo, &NewWorktree::default())
            .expect("create");
        let write = |name: &str, text: &str| {
            std::fs::write(wt.path.join(name), text).expect("write");
        };
        write(".gitattributes", "*.js -diff\n");
        write("app.js", "k = 'q8w7e6r5t4y3u2'\n");
        // A program that looks for keys.
        write("tool.bin", "a\0b-----BEGIN PRIVATE KEY-----\n");
        stage_all(&wt).expect("stage");
        assert_eq!(
            list(&staged(&wt).expect("staged")),
            "app.js:1 (API_KEY from .env)"
        );
        // Committed by the agent, then taken out again.
        wt.git(&["commit", "-q", "-m", "with it"]).expect("commit");
        let found = in_branch(&wt).expect("in branch");
        assert_eq!(list(&found), "app.js:1 (API_KEY from .env)");
        assert_eq!(advice(&found), "take them out");
        write("app.js", "k = ''\n");
        commit_all(&wt, "without").expect("commit");
        let found = in_branch(&wt).expect("in branch");
        assert!(
            list(&found).contains("in the history: commit "),
            "{found:?}"
        );
        assert!(advice(&found).contains("rewrite"));
    }

    #[test]
    fn added_lines_are_searched_and_the_value_never_shown() {
        let env = parse_env("API_KEY=q8w7e6r5t4y3u2");
        let diff = "diff --git a/x b/x\n--- a/x\n+++ b/dir/x y.rs\t\n@@ -3 +3,2 @@ fn a()\n\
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
