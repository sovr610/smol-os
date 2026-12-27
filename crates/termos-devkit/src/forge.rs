// SPDX-License-Identifier: GPL-3.0-or-later
//! Where a repository's pull requests are: GitHub or GitLab, theirs or a
//! company's own (M14g, D-157).
//!
//! - [`Place`] is a repository there, read from a remote's address;
//!   [`Pull`] is one pull request (GitLab: merge request) with a number.
//!   Only what was read into these is ever part of a command or a request.
//! - [`tool`] asks through the user's own `gh` or `glab`: TermOS keeps no
//!   sign-in of its own. [`github`] and [`gitlab`] read the answers into a
//!   [`look::Look`], and [`logs`] finds the failed step in a job's log.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::checkout::Checkout;
use crate::worktrees::{self, WorktreeError};
use look::Look;
use tool::{Ask, Trouble};

pub mod github;
pub mod gitlab;
pub mod logs;
pub mod look;
pub mod tool;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    GitHub,
    GitLab,
}

impl Kind {
    /// The program that asks it.
    pub fn program(self) -> &'static str {
        match self {
            Self::GitHub => "gh",
            Self::GitLab => "glab",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::GitHub => "GitHub",
            Self::GitLab => "GitLab",
        }
    }
}

/// A repository on a forge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Place {
    pub kind: Kind,
    /// `github.com`
    pub host: String,
    /// `owner/name`; on GitLab also `group/sub/name`.
    pub repo: String,
}

/// A part of a repository's path, as the forges allow them. It becomes a part
/// of requests and of arguments.
fn is_part(s: &str) -> bool {
    (1..=255).contains(&s.len())
        && !s.starts_with('-')
        && !matches!(s, "." | "..")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.+~".contains(&b))
}

fn is_host(s: &str) -> bool {
    (1..=253).contains(&s.len())
        && s.starts_with(|c: char| c.is_ascii_alphanumeric())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-.".contains(&b))
}

fn is_repo(kind: Kind, repo: &str) -> bool {
    let parts = repo.split('/').count();
    let fine = match kind {
        Kind::GitHub => parts == 2,
        Kind::GitLab => (2..=22).contains(&parts),
    };
    // `-` begins the forge's own pages.
    fine && repo.split('/').all(is_part)
}

/// Whose forge `host` is, by its name alone.
fn known(host: &str) -> Option<Kind> {
    if host == "github.com" || host.starts_with("github.") || host.ends_with(".ghe.com") {
        Some(Kind::GitHub)
    } else if host.contains("gitlab") {
        Some(Kind::GitLab)
    } else {
        None
    }
}

/// The host, the path and whether it is one for ssh, of a remote's address:
/// `git@github.com:o/r.git`, `ssh://git@host:22/o/r`,
/// `https://gitlab.example.com/group/r`.
fn address(url: &str) -> Option<(String, &str, bool)> {
    let url = url.trim();
    let (host, path, ssh) = if let Some((scheme, rest)) = url.split_once("://") {
        let ssh = match scheme.to_ascii_lowercase().as_str() {
            "https" | "http" | "git" => false,
            "ssh" | "git+ssh" | "ssh+git" => true,
            _ => return None,
        };
        let (host, path) = rest.split_once('/')?;
        let host = host.rsplit('@').next().unwrap_or(host);
        (host.split(':').next().unwrap_or(host), path, ssh)
    } else {
        let (user_host, path) = url.split_once(':')?;
        let host = user_host.rsplit('@').next().unwrap_or(user_host);
        (host, path.trim_start_matches('/'), true)
    };
    let path = path.trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let host = host.to_ascii_lowercase();
    is_host(&host).then_some((host, path, ssh))
}

/// The name on the web of a host that is one of their ways in through its
/// port.
fn on_the_web(host: &str) -> String {
    match host {
        "ssh.github.com" | "www.github.com" => "github.com".to_owned(),
        "altssh.gitlab.com" | "www.gitlab.com" => "gitlab.com".to_owned(),
        _ => host.to_owned(),
    }
}

/// The repository that a remote's address names. `alias` says which computer
/// a name of the user's SSH settings stands for; `signed_in` which forge a
/// host is that its name does not tell, because `gh` or `glab` is signed in
/// there.
pub fn place_of(
    remote_url: &str,
    alias: &dyn Fn(&str) -> Option<String>,
    signed_in: &dyn Fn(&str) -> Option<Kind>,
) -> Option<Place> {
    let (host, path, ssh) = address(remote_url)?;
    let mut host = on_the_web(&host);
    if ssh && let Some(real) = alias(&host).filter(|h| is_host(h)) {
        let real = on_the_web(&real.to_ascii_lowercase());
        // `github.com-work` only looks like a forge. But of a forge that ssh
        // reaches under another name, the web knows its own.
        if known(&real).is_some() || known(&host).is_none() {
            host = real;
        }
    }
    let kind = known(&host).or_else(|| signed_in(&host))?;
    is_repo(kind, path).then(|| Place {
        kind,
        host,
        repo: path.to_owned(),
    })
}

impl Place {
    pub fn owner(&self) -> &str {
        self.repo.split_once('/').map_or("", |(o, _)| o)
    }

    /// The same repository: the forges do not tell `A/b` from `a/B`.
    pub fn is(&self, other: &Self) -> bool {
        self.kind == other.kind && self.host == other.host && self.has_name(&other.repo)
    }

    pub fn has_name(&self, repo: &str) -> bool {
        self.repo.eq_ignore_ascii_case(repo)
    }

    /// Its page.
    pub fn web(&self) -> String {
        format!("https://{}/{}", self.host, self.repo)
    }

    /// As `--repo` takes it. Always with the host: without one they take the
    /// server the user is signed in to, or that the environment names.
    pub fn argument(&self) -> String {
        match self.kind {
            Kind::GitHub => format!("{}/{}", self.host, self.repo),
            Kind::GitLab => self.web(),
        }
    }
}

/// `text` as a part of an address.
pub(crate) fn encoded(text: &str, keep: &[u8]) -> String {
    let mut out = String::with_capacity(text.len());
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) || keep.contains(&b) {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The page that opens a pull request of `branch`, which was pushed to
/// `from`, into `base` of `to`.
pub fn compare_link(to: &Place, base: &str, from: &Place, branch: &str) -> String {
    let (base, branch) = (encoded(base, b"/"), encoded(branch, b"/"));
    match to.kind {
        Kind::GitHub => {
            let head = if to.is(from) {
                branch
            } else {
                format!("{}:{branch}", from.owner())
            };
            format!("{}/compare/{base}...{head}?expand=1", to.web())
        }
        // It begins in the repository with the branch, and goes to the one
        // that was forked.
        Kind::GitLab => format!(
            "{}/-/merge_requests/new?merge_request%5Bsource_branch%5D={branch}&merge_request%5Btarget_branch%5D={base}",
            from.web()
        ),
    }
}

/// A pull request, or a merge request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pull {
    pub place: Place,
    pub number: u64,
}

impl Pull {
    /// Reads the address of one: `https`, and nothing but it.
    pub fn parse(url: &str, kind: Kind) -> Option<Self> {
        let rest = url.trim().strip_prefix("https://")?;
        let (host, path) = rest.split_once('/')?;
        let path = path.trim_end_matches('/');
        let (repo, number) = path.rsplit_once('/')?;
        let repo = match kind {
            Kind::GitHub => repo.strip_suffix("/pull")?,
            Kind::GitLab => repo.strip_suffix("/-/merge_requests")?,
        };
        let number = number
            .bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| number.parse::<u64>().ok())
            .flatten()
            // GitHub's own type for it.
            .filter(|n| (1..=u64::from(i32::MAX.unsigned_abs())).contains(n))?;
        let host = host.to_ascii_lowercase();
        (is_host(&host) && is_repo(kind, repo)).then(|| Self {
            place: Place {
                kind,
                host,
                repo: repo.to_owned(),
            },
            number,
        })
    }

    pub fn url(&self) -> String {
        let page = match self.place.kind {
            Kind::GitHub => "pull",
            Kind::GitLab => "-/merge_requests",
        };
        format!("{}/{page}/{}", self.place.web(), self.number)
    }

    /// `#12`, `!12`
    pub fn label(&self) -> String {
        match self.place.kind {
            Kind::GitHub => format!("#{}", self.number),
            Kind::GitLab => format!("!{}", self.number),
        }
    }

    /// `pull request #12`
    pub fn words(&self) -> String {
        match self.place.kind {
            Kind::GitHub => format!("pull request #{}", self.number),
            Kind::GitLab => format!("merge request !{}", self.number),
        }
    }
}

/// A remote whose repository is known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Remote {
    pub name: String,
    pub place: Place,
    /// What `gh repo set-default` wrote about it, or glab when it had asked.
    pub resolved: Option<String>,
}

/// The repository that pull requests from `pushed` go to, as gh and glab
/// choose it when they cannot ask: the one that was set, else the remote
/// `upstream`, `github` or `origin`, else `pushed` itself.
pub fn base_of(remotes: &[Remote], pushed: &Place) -> Place {
    let score = |r: &Remote| match r.name.to_ascii_lowercase().as_str() {
        "upstream" => 0,
        "github" => 1,
        "origin" => 2,
        _ => 3,
    };
    let mut same: Vec<&Remote> = remotes
        .iter()
        .filter(|r| r.place.kind == pushed.kind && r.place.host == pushed.host)
        .collect();
    same.sort_by_key(|r| score(r));
    let set = same.iter().find_map(|r| {
        let word = r.resolved.as_deref()?.trim();
        let name = word.strip_prefix("base:").unwrap_or(word);
        if name == "base" {
            return Some(r.place.clone());
        }
        is_repo(pushed.kind, name).then(|| Place {
            repo: name.to_owned(),
            ..pushed.clone()
        })
    });
    let first = || same.first().filter(|r| score(r) < 3);
    set.or_else(|| first().map(|r| r.place.clone()))
        .unwrap_or_else(|| pushed.clone())
}

/// The remotes of a checkout that are on a forge.
pub fn remotes_of(at: &dyn Checkout, place: &dyn Fn(&str) -> Option<Place>) -> Vec<Remote> {
    let names = at.git(&["remote"]).unwrap_or_default();
    names
        .lines()
        .filter_map(|name| {
            let url = at.git(&["remote", "get-url", name]).ok()?;
            let place = place(&url)?;
            // The last one is what older versions of glab wrote.
            let keys: &[&str] = match place.kind {
                Kind::GitHub => &["gh-resolved"],
                Kind::GitLab => &["glab-resolved-base", "glab-resolved"],
            };
            let resolved = keys.iter().find_map(|key| {
                let key = format!("remote.{name}.{key}");
                at.git(&["config", "--get", &key]).ok()
            });
            Some(Remote {
                name: name.to_owned(),
                place,
                resolved: resolved
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty()),
            })
        })
        .collect()
}

/// Where a branch is pushed to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pushed {
    /// The remote's name.
    pub remote: String,
    /// `None`: it is on no forge that TermOS knows.
    pub place: Option<Place>,
    /// Its name there.
    pub branch: String,
}

pub fn pushed(
    at: &dyn Checkout,
    branch: &str,
    place: &dyn Fn(&str) -> Option<Place>,
) -> Result<Pushed, WorktreeError> {
    let (remote, url) = worktrees::remote_of(at, branch)?;
    // Some fetch from one repository, and push to another.
    let to = at.git(&["remote", "get-url", "--push", &remote]).ok();
    let place = match to.filter(|t| t.trim() != url) {
        Some(to) => place(&to).or_else(|| place(&url)),
        None => place(&url),
    };
    let full = at.git(&[
        "rev-parse",
        "--symbolic-full-name",
        &format!("{branch}@{{push}}"),
    ]);
    let full = full.unwrap_or_default();
    let there = full
        .trim()
        .strip_prefix("refs/remotes/")
        .and_then(|b| b.strip_prefix(&remote)?.strip_prefix('/'));
    Ok(Pushed {
        branch: there.unwrap_or(branch).to_owned(),
        remote,
        place,
    })
}

/// Asks a forge again and again, and remembers what it needs to know only
/// once.
#[derive(Debug, Default)]
pub struct Reader {
    known: gitlab::Known,
}

impl Reader {
    /// How `pull` stands now.
    pub fn look(&mut self, ask: &dyn Ask, pull: &Pull) -> Result<Look, Trouble> {
        match pull.place.kind {
            Kind::GitHub => github::look(ask, pull),
            Kind::GitLab => gitlab::look(ask, pull, &mut self.known),
        }
    }
}

/// The open pull request of `branch` as it was pushed to `from`: there, or
/// in the repository that is a fork of.
pub fn find(ask: &dyn Ask, from: &Place, branch: &str) -> Result<Option<Pull>, Trouble> {
    match from.kind {
        Kind::GitHub => github::find(ask, from, branch),
        Kind::GitLab => gitlab::find(ask, from, branch),
    }
}

/// [`place_of`] with the user's SSH settings, and the forges that `gh` and
/// `glab` are signed in to.
pub fn place_here(remote_url: &str, state_dir: &Path) -> Option<Place> {
    place_of(remote_url, &termos_core::ssh_config::hostname_of, &|host| {
        tool::signed_in(host, state_dir)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nobody(_: &str) -> Option<Kind> {
        None
    }

    fn at(kind: Kind, host: &str, repo: &str) -> Place {
        Place {
            kind,
            host: host.into(),
            repo: repo.into(),
        }
    }

    #[test]
    fn a_forge_is_known_by_its_host_an_alias_or_a_sign_in() {
        let alias = |name: &str| match name {
            "work" => Some("github.com".to_owned()),
            "lab" => Some("altssh.gitlab.com".to_owned()),
            "github-as-other" | "github.com-work" => Some("github.com".to_owned()),
            "github.com-443" => Some("ssh.github.com".to_owned()),
            "gitlab-work" => Some("gitlab.example.com".to_owned()),
            // Only ssh goes there.
            "gitlab.example.org" => Some("10.0.0.5".to_owned()),
            _ => None,
        };
        let of = |url: &str| place_of(url, &alias, &nobody);
        let hub = Some(at(Kind::GitHub, "github.com", "owner/repo"));
        for url in [
            "git@github.com:owner/repo.git",
            "https://github.com/owner/repo",
            "https://user:pw@github.com/owner/repo.git/",
            "ssh://git@github.com:22/owner/repo.git",
            "ssh://git@ssh.github.com:443/owner/repo.git",
            "git@work:owner/repo.git",
            "github-as-other:owner/repo",
            // As GitHub's own guide has it for a second account.
            "git@github.com-work:owner/repo.git",
            "git@github.com-443:owner/repo.git",
            "HTTPS://GitHub.com/owner/repo",
        ] {
            assert_eq!(of(url), hub, "{url}");
        }
        let lab = Some(at(Kind::GitLab, "gitlab.com", "group/sub/name"));
        for url in [
            "git@lab:group/sub/name.git",
            "ssh://git@altssh.gitlab.com:443/group/sub/name.git",
        ] {
            assert_eq!(of(url), lab, "{url}");
        }
        assert_eq!(
            of("https://acme.ghe.com/o/r"),
            Some(at(Kind::GitHub, "acme.ghe.com", "o/r"))
        );
        assert_eq!(
            of("https://user@gitlab.example.com/group/sub/r.git"),
            Some(at(Kind::GitLab, "gitlab.example.com", "group/sub/r"))
        );
        assert_eq!(
            of("git@gitlab-work:group/r.git"),
            Some(at(Kind::GitLab, "gitlab.example.com", "group/r"))
        );
        assert_eq!(
            of("git@gitlab.example.org:group/r.git"),
            Some(at(Kind::GitLab, "gitlab.example.org", "group/r"))
        );
        // An alias is ssh's: the web does not know it.
        assert_eq!(of("https://work/owner/repo"), None);
        // One that only the tools know.
        let url = "git@code.example.com:team/app.git";
        assert_eq!(of(url), None);
        let asked = std::cell::RefCell::new(Vec::new());
        let signed_in = |host: &str| {
            asked.borrow_mut().push(host.to_owned());
            (host == "code.example.com").then_some(Kind::GitLab)
        };
        assert_eq!(
            place_of(url, &alias, &signed_in),
            Some(at(Kind::GitLab, "code.example.com", "team/app"))
        );
        place_of("https://github.com/o/r", &alias, &signed_in);
        assert_eq!(*asked.borrow(), ["code.example.com"], "only the unknown");
        for none in [
            "/srv/git/r.git",
            "C:\\srv\\r.git",
            "file:///srv/r.git",
            "https://example.com/r.git",
            "https://github.com/owner",
            "https://github.com/owner/repo/more",
            "https://github.com/../repo",
            "https://github.com/owner/-x",
            "git@github.com:owner/re po",
            "",
        ] {
            assert_eq!(of(none), None, "{none}");
        }
    }

    /// With the server's name: without one, both programs take the server
    /// that the user is signed in to, or that the environment names.
    #[test]
    fn an_argument_names_the_server_too() {
        for (kind, host, says) in [
            (Kind::GitHub, "github.com", "github.com/o/r"),
            (Kind::GitHub, "acme.ghe.com", "acme.ghe.com/o/r"),
            (Kind::GitLab, "gitlab.com", "https://gitlab.com/o/r"),
        ] {
            assert_eq!(at(kind, host, "o/r").argument(), says);
        }
    }

    /// It becomes a part of requests, and of what an agent reads.
    #[test]
    fn an_address_is_not_a_pull_request_unless_it_is_one() {
        let hub = |url: &str| Pull::parse(url, Kind::GitHub);
        let p = hub("https://github.com/o/r/pull/12").expect("one");
        assert_eq!((p.number, p.place.repo.as_str()), (12, "o/r"));
        assert_eq!(p.url(), "https://github.com/o/r/pull/12");
        assert_eq!(
            (p.label(), p.words()),
            ("#12".into(), "pull request #12".into())
        );
        assert_eq!(hub("https://GitHub.com/o/r/pull/12/"), Some(p));
        for none in [
            "http://github.com/o/r/pull/12",
            "https://github.com/o/r/pull/12/files",
            "https://github.com/o/r/pull/12?x=1",
            "https://github.com/o/r/pull/12#c",
            "https://github.com/o/r/pull/0",
            "https://github.com/o/r/pull/+12",
            "https://github.com/o/r/pull/99999999999",
            "https://github.com/o/r/issues/12",
            "https://github.com/o/pull/12",
            "https://me@github.com/o/r/pull/12",
            "https://github.com:8443/o/r/pull/12",
            "https://github.com/o/r\n/pull/12",
            "https://github.com/o/-r/pull/12",
            "https://gitlab.com/g/r/-/merge_requests/3",
        ] {
            assert_eq!(hub(none), None, "{none}");
        }
        let lab = Pull::parse("https://gitlab.com/g/s/r/-/merge_requests/3", Kind::GitLab);
        let lab = lab.expect("one");
        assert_eq!(lab.place.repo, "g/s/r");
        assert_eq!(
            (lab.label(), lab.words()),
            ("!3".into(), "merge request !3".into())
        );
        assert_eq!(lab.url(), "https://gitlab.com/g/s/r/-/merge_requests/3");
    }

    /// As git and the two programs keep them in the repository's settings.
    #[test]
    fn remotes_and_where_a_branch_is_pushed_are_read_from_git() {
        use crate::changes::tests::{repo, run};
        let (_dir, own) = repo();
        let set = |args: &[&str]| {
            run(own.path(), args);
        };
        let place = |url: &str| place_of(url, &|_| None, &nobody);
        let to = || {
            let p = pushed(&own, "fix", &place).expect("pushed");
            let repo = p.place.map(|p| p.repo);
            (p.remote, repo.unwrap_or_default(), p.branch)
        };
        let is = |a: &str, b: &str, c: &str| (a.to_owned(), b.to_owned(), c.to_owned());
        assert!(pushed(&own, "fix", &place).is_err(), "there is no remote");
        set(&["remote", "add", "origin", "https://github.com/up/r.git"]);
        set(&["remote", "add", "me", "git@github.com:you/r.git"]);
        set(&["remote", "add", "lab", "https://gitlab.com/g/r.git"]);
        set(&["remote", "add", "disk", "/srv/r.git"]);
        assert_eq!(to(), is("origin", "up/r", "fix"));
        // A fork of one's own is pushed to, however git was told.
        set(&["config", "branch.fix.remote", "lab"]);
        assert_eq!(to(), is("lab", "g/r", "fix"));
        set(&["config", "remote.pushDefault", "me"]);
        assert_eq!(to(), is("me", "you/r", "fix"));
        set(&["config", "branch.fix.pushRemote", "origin"]);
        set(&[
            "remote",
            "set-url",
            "--push",
            "origin",
            "git@github.com:you/r.git",
        ]);
        assert_eq!(to(), is("origin", "you/r", "fix"));
        // Under another name there.
        set(&["branch", "fix"]);
        set(&["config", "push.default", "upstream"]);
        set(&["config", "branch.fix.pushRemote", "me"]);
        set(&["config", "branch.fix.remote", "me"]);
        set(&["config", "branch.fix.merge", "refs/heads/you/fix"]);
        set(&["update-ref", "refs/remotes/me/you/fix", "HEAD"]);
        assert_eq!(to(), is("me", "you/r", "you/fix"));

        set(&["config", "remote.me.gh-resolved", "base"]);
        set(&["config", "remote.lab.glab-resolved", "base:old/r"]);
        let resolved = || {
            let all = remotes_of(&own, &place).into_iter();
            let all = all.map(|r| (r.name, r.resolved.unwrap_or_default()));
            all.collect::<std::collections::BTreeMap<_, _>>()
        };
        let all = resolved();
        assert_eq!(all.len(), 3, "not the one that is on no forge: {all:?}");
        assert_eq!((all["me"].as_str(), all["origin"].as_str()), ("base", ""));
        assert_eq!(all["lab"], "base:old/r");
        set(&["config", "remote.lab.glab-resolved-base", "base:new/r"]);
        assert_eq!(resolved()["lab"], "base:new/r");
    }

    #[test]
    fn a_fork_goes_to_its_upstream() {
        let hub = |repo: &str| at(Kind::GitHub, "github.com", repo);
        let remote = |name: &str, repo: &str, resolved: Option<&str>| Remote {
            name: name.into(),
            place: hub(repo),
            resolved: resolved.map(str::to_owned),
        };
        let mine = hub("you/stream");
        let base = |all: &[Remote]| base_of(all, &mine).repo;
        assert_eq!(base(&[remote("origin", "you/stream", None)]), "you/stream");
        // The clone is of the original, the fork came later.
        assert_eq!(
            base(&[
                remote("me", "you/stream", None),
                remote("origin", "up/stream", None)
            ]),
            "up/stream"
        );
        assert_eq!(
            base(&[
                remote("origin", "you/stream", None),
                remote("upstream", "up/stream", None)
            ]),
            "up/stream"
        );
        // What the user has set with `gh repo set-default` goes before.
        assert_eq!(
            base(&[
                remote("origin", "you/stream", Some("base")),
                remote("upstream", "up/stream", None)
            ]),
            "you/stream"
        );
        assert_eq!(
            base(&[remote("origin", "you/stream", Some("other/stream"))]),
            "other/stream"
        );
        assert_eq!(
            base(&[remote("origin", "you/stream", Some("--web x"))]),
            "you/stream",
            "no name of a repository"
        );
        // Another forge's is no upstream.
        let elsewhere = Remote {
            place: at(Kind::GitLab, "gitlab.com", "up/stream"),
            ..remote("upstream", "", None)
        };
        assert_eq!(base(&[elsewhere]), "you/stream");
        assert_eq!(base(&[remote("a", "x/y", None)]), "you/stream");

        assert_eq!(
            compare_link(&hub("up/stream"), "main", &mine, "termos/x#1"),
            "https://github.com/up/stream/compare/main...you:termos/x%231?expand=1"
        );
        assert_eq!(
            compare_link(&mine, "main", &mine, "termos/x"),
            "https://github.com/you/stream/compare/main...termos/x?expand=1"
        );
        let lab = at(Kind::GitLab, "gitlab.com", "you/stream");
        assert_eq!(
            compare_link(&lab, "main", &lab, "x"),
            "https://gitlab.com/you/stream/-/merge_requests/new?merge_request%5Bsource_branch%5D=x&merge_request%5Btarget_branch%5D=main"
        );
    }
}
