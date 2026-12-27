// SPDX-License-Identifier: GPL-3.0-or-later
//! The SSH hosts the menus and the palette offer (M13b, D-120): the `Host`
//! names in `~/.ssh/config` and the files it `Include`s.
//!
//! Only plain names are kept: patterns (`*`, `?`, `!`) are not hosts one
//! can open, and `Match` blocks are skipped. Opening one runs the user's
//! own `ssh HOST`, so everything else in the file still applies. It lives
//! in termos-core because the desktop's menus read it (D-117).
//!
//! [`parse`] is fuzzed by `fuzz/fuzz_targets/ssh_config.rs`.

use std::path::{Path, PathBuf};

/// The deepest `Include` followed.
const MAX_DEPTH: usize = 8;

/// The most hosts kept.
pub const MAX_HOSTS: usize = 500;

/// A file's lines: the keyword and its arguments. `Key value`,
/// `Key=value` and quoted arguments are understood; comments are not
/// lines.
fn lines(text: &str) -> impl Iterator<Item = (String, Vec<String>)> + '_ {
    text.lines().filter_map(|line| {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            return None;
        }
        let split = line
            .find(|c: char| c.is_whitespace() || c == '=')
            .unwrap_or(line.len());
        let key = line[..split].to_ascii_lowercase();
        let rest = line[split..].trim_start_matches(|c: char| c.is_whitespace() || c == '=');
        Some((key, words(rest)))
    })
}

/// Arguments split at spaces, `"quoted parts"` kept whole.
fn words(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut any = false;
    for c in text.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                any = true;
            }
            '#' if !quoted && cur.is_empty() => break,
            c if c.is_whitespace() && !quoted => {
                if any {
                    out.push(std::mem::take(&mut cur));
                    any = false;
                }
            }
            c => {
                cur.push(c);
                any = true;
            }
        }
    }
    if any {
        out.push(cur);
    }
    out
}

/// Whether a `Host` argument is a plain name, not a pattern.
fn plain(name: &str) -> bool {
    !name.is_empty()
        && !name.contains(['*', '?', '!', '%'])
        && !name.chars().any(|c| c.is_control() || c.is_whitespace())
}

/// The hosts in one file's text, and the files it includes (as written).
pub fn parse(text: &str) -> (Vec<String>, Vec<String>) {
    let mut hosts = Vec::new();
    let mut includes = Vec::new();
    let mut in_match = false;
    for (key, args) in lines(text) {
        match key.as_str() {
            "host" => {
                in_match = false;
                for a in args {
                    if plain(&a) && !hosts.contains(&a) && hosts.len() < MAX_HOSTS {
                        hosts.push(a);
                    }
                }
            }
            "match" => in_match = true,
            // An Include inside a Match applies only when it matches.
            "include" if !in_match => includes.extend(args),
            _ => {}
        }
    }
    (hosts, includes)
}

/// The files an `Include` argument names: relative ones are in `~/.ssh`,
/// `~` is the home folder, and `*` and `?` in the last part match names.
fn expand(arg: &str, ssh_dir: &Path, home: &Path) -> Vec<PathBuf> {
    let path = match arg.strip_prefix("~/") {
        Some(rest) => home.join(rest),
        None => {
            let p = Path::new(arg);
            if p.is_absolute() {
                p.to_owned()
            } else {
                ssh_dir.join(p)
            }
        }
    };
    let Some(pattern) = path.file_name().and_then(|n| n.to_str()) else {
        return Vec::new();
    };
    if !pattern.contains(['*', '?']) {
        return vec![path];
    }
    let Some(dir) = path.parent() else {
        return Vec::new();
    };
    let mut found: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_str().is_some_and(|n| glob(pattern, n)))
        .map(|e| e.path())
        .collect();
    found.sort();
    found
}

/// `*` and `?` matching, as ssh does for file names.
fn glob(pattern: &str, name: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let n: Vec<char> = name.chars().collect();
    let (mut pi, mut ni) = (0, 0);
    let (mut star, mut mark) = (None, 0);
    while ni < n.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == n[ni]) {
            pi += 1;
            ni += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ni;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ni = mark;
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|c| *c == '*')
}

/// Every host in `config` and what it includes, in order, each once.
pub fn hosts_in(config: &Path, home: &Path) -> Vec<String> {
    let ssh_dir = config
        .parent()
        .map_or_else(|| home.join(".ssh"), Path::to_owned);
    let mut out = Vec::new();
    let mut seen = Vec::new();
    walk(config, &ssh_dir, home, 0, &mut out, &mut seen);
    out
}

fn walk(
    file: &Path,
    ssh_dir: &Path,
    home: &Path,
    depth: usize,
    out: &mut Vec<String>,
    seen: &mut Vec<PathBuf>,
) {
    if depth > MAX_DEPTH || seen.iter().any(|s| s == file) {
        return;
    }
    seen.push(file.to_owned());
    let Ok(text) = std::fs::read_to_string(file) else {
        return;
    };
    let (hosts, includes) = parse(&text);
    for h in hosts {
        if !out.contains(&h) && out.len() < MAX_HOSTS {
            out.push(h);
        }
    }
    for inc in includes {
        for f in expand(&inc, ssh_dir, home) {
            walk(&f, ssh_dir, home, depth + 1, out, seen);
        }
    }
}

/// The most files read to find what one name stands for.
const MAX_FILES: usize = 200;

/// Whether the arguments of a `Host` line are about `name`: one of its
/// patterns is, and none that is taken out with `!`.
fn is_about(patterns: &[String], name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    let mut found = false;
    for p in patterns {
        let p = p.to_ascii_lowercase();
        match p.strip_prefix('!') {
            Some(not) if glob(not, &name) => return false,
            Some(_) => {}
            None => found |= glob(&p, &name),
        }
    }
    found
}

/// What a file says of the computer behind a name.
#[derive(Debug, PartialEq, Eq)]
enum Says {
    Is(String),
    /// Look in here first.
    Include(String),
}

/// What `text` says of `alias`, in the order ssh reads it. The first word
/// counts. Of `Match` only `all` is followed: the others would have to run
/// something, or to know more.
fn says_of(text: &str, alias: &str, active: bool) -> Vec<Says> {
    let mut active = active;
    let mut out = Vec::new();
    for (key, args) in lines(text) {
        match key.as_str() {
            "host" => active = is_about(&args, alias),
            "match" => active = args.len() == 1 && args[0].eq_ignore_ascii_case("all"),
            "hostname" if active => {
                if let Some(h) = args.first() {
                    let h = h.replace("%%", "\0").replace("%h", alias);
                    out.push(Says::Is(h.replace('\0', "%")));
                }
            }
            "include" if active => out.extend(args.into_iter().map(Says::Include)),
            _ => {}
        }
    }
    out
}

/// The computer that `alias` stands for in one file's text, but for what it
/// includes.
pub fn hostname_in_text(text: &str, alias: &str) -> Option<String> {
    let all = says_of(text, alias, true).into_iter();
    let mut named = all.filter_map(|s| match s {
        Says::Is(h) => Some(h),
        Says::Include(_) => None,
    });
    named.next().filter(|h| valid_host(h))
}

/// The computer that `alias` stands for (`HostName`) in `config` and what it
/// includes. Ssh itself is not asked (`ssh -G`): it would run the commands
/// that `Match exec` names.
pub fn hostname_in(config: &Path, home: &Path, alias: &str) -> Option<String> {
    let ssh_dir = config
        .parent()
        .map_or_else(|| home.join(".ssh"), Path::to_owned);
    let mut left = MAX_FILES;
    hostname_from(config, &ssh_dir, home, alias, 0, &mut left).filter(|h| valid_host(h))
}

fn hostname_from(
    file: &Path,
    ssh_dir: &Path,
    home: &Path,
    alias: &str,
    depth: usize,
    left: &mut usize,
) -> Option<String> {
    if depth > MAX_DEPTH || *left == 0 {
        return None;
    }
    *left -= 1;
    let text = std::fs::read_to_string(file).ok()?;
    says_of(&text, alias, true)
        .into_iter()
        .find_map(|says| match says {
            Says::Is(h) => Some(h),
            Says::Include(arg) => expand(&arg, ssh_dir, home)
                .iter()
                .find_map(|f| hostname_from(f, ssh_dir, home, alias, depth + 1, left)),
        })
}

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

/// [`hostname_in`] the user's own settings.
pub fn hostname_of(alias: &str) -> Option<String> {
    let home = home()?;
    hostname_in(&home.join(".ssh").join("config"), &home, alias)
}

/// The user's hosts: `~/.ssh/config` and its includes.
pub fn user_hosts() -> Vec<String> {
    let Some(home) = home() else {
        return Vec::new();
    };
    hosts_in(&home.join(".ssh").join("config"), &home)
}

/// Whether `host` is safe to give `ssh` as its destination argument: not
/// an option, no spaces or control characters.
pub fn valid_host(host: &str) -> bool {
    plain(host) && !host.starts_with('-') && host.len() <= 255
}

/// `hosts` with the ones in `recent` (newest first) first.
pub fn recent_first(hosts: Vec<String>, recent: &[String]) -> Vec<String> {
    let mut out: Vec<String> = recent
        .iter()
        .filter(|r| hosts.contains(r))
        .cloned()
        .collect();
    out.extend(hosts.into_iter().filter(|h| !recent.contains(h)));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_patterns_and_match_blocks() {
        let (hosts, includes) = parse(
            "# mine\n\
             Host web db \"lab box\"\n  User me\n\
             Host *.internal !bad\n\
             Host=jump\n\
             Match host x\n  Include matched.conf\n\
             Host after\n\
             Include conf.d/*.conf extra\n\
             host web\n",
        );
        assert_eq!(hosts, vec!["web", "db", "jump", "after"]);
        assert_eq!(includes, vec!["conf.d/*.conf", "extra"]);
    }

    #[test]
    fn includes_are_followed_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ssh = dir.path().join(".ssh");
        std::fs::create_dir_all(ssh.join("conf.d")).expect("mkdir");
        std::fs::write(
            ssh.join("config"),
            "Include conf.d/*.conf\nInclude ~/.ssh/config\nHost main\n",
        )
        .expect("write");
        std::fs::write(ssh.join("conf.d/a.conf"), "Host alpha\n").expect("write");
        std::fs::write(ssh.join("conf.d/b.conf"), "Host beta main\n").expect("write");
        std::fs::write(ssh.join("conf.d/skip.txt"), "Host nope\n").expect("write");
        let hosts = hosts_in(&ssh.join("config"), dir.path());
        assert_eq!(hosts, vec!["main", "alpha", "beta"]);
    }

    /// As `man ssh_config` has it: the first word counts, from top to bottom.
    #[test]
    fn an_alias_is_the_computer_it_stands_for() {
        let text = "Host work home\n  User git\n  HostName github.com\n\
                    Host work\n  HostName late.example.com\n\
                    Host lab-*  !lab-old\n  HostName %h.example.com\n\
                    Match exec \"touch /tmp/x\"\n  HostName never.example.com\n\
                    Match all\n  HostName rest.example.com\n";
        let of = |alias: &str| hostname_in_text(text, alias);
        assert_eq!(of("work").as_deref(), Some("github.com"));
        assert_eq!(of("lab-7").as_deref(), Some("lab-7.example.com"));
        assert_eq!(of("lab-old").as_deref(), Some("rest.example.com"));
        assert_eq!(hostname_in_text("Host x\n User y\n", "x"), None);
        assert_eq!(
            hostname_in_text("HostName -oProxyCommand=x\n", "x"),
            None,
            "an option is no computer"
        );

        let dir = tempfile::tempdir().expect("tempdir");
        let ssh = dir.path().join(".ssh");
        std::fs::create_dir_all(ssh.join("conf.d")).expect("mkdir");
        let write = |name: &str, text: &str| std::fs::write(ssh.join(name), text).expect("write");
        write(
            "config",
            "Host other\n  Include conf.d/other.conf\nHost *\n  Include conf.d/all-*.conf config\n",
        );
        write("conf.d/other.conf", "HostName other.example.com\n");
        write("conf.d/all-a.conf", "Host work\n  HostName gitlab.com\n");
        let of = |alias: &str| hostname_in(&ssh.join("config"), dir.path(), alias);
        assert_eq!(of("work").as_deref(), Some("gitlab.com"));
        assert_eq!(of("other").as_deref(), Some("other.example.com"));
        assert_eq!(of("nobody"), None);
    }

    #[test]
    fn globs_hosts_and_recent() {
        assert!(glob("*.conf", "a.conf"));
        assert!(glob("a?c", "abc"));
        assert!(!glob("*.conf", "a.txt"));
        assert!(glob("*", ""));
        assert!(valid_host("web-1.example.org"));
        assert!(!valid_host("-oProxyCommand=x"));
        assert!(!valid_host("a b"));
        assert_eq!(
            recent_first(
                vec!["a".into(), "b".into(), "c".into()],
                &["c".into(), "gone".into()]
            ),
            vec!["c", "a", "b"]
        );
    }
}
