// SPDX-License-Identifier: GPL-3.0-or-later
//! Which addresses Claude Code reaches in its box (D-168): what it needs
//! itself, and what the user allowed already, here or in Claude Code. A
//! project has no say in it. The windows of agent CLIs go by the same
//! ([`super::for_a_window`], D-171).
//!
//! The wall itself is [`termos_ai::wall`].

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::Path;

use serde_json::Value;
use termos_ai::wall::next::{self, Next};
use termos_ai::wall::{Door, Found, MOST_DOORS, Mode, Rules, lists};
use termos_core::hosts::{Host, HostRule, Target};
use termos_devkit::worktrees;

use super::ClaudeSettings;
use super::left::PAGE;

/// Why there is no limit elsewhere (D-163).
pub const LINUX_ONLY: &str = "TermOS can do that on Linux only";

/// Where the box has no wall, for the task's log.
pub fn open(why: &str) -> String {
    format!("Claude Code's network is not limited: {why}")
}

/// Whose network it is.
#[derive(Debug, Clone, Copy)]
pub struct Of<'a> {
    /// `Claude Code`.
    pub who: &'a str,
    pub needs: lists::List,
    /// The setting where the user names hosts.
    pub list: &'a str,
}

/// The harness's.
pub(super) const TASKS: Of<'static> = Of {
    who: "Claude Code",
    needs: lists::CLAUDE,
    list: "claude-hosts",
};

/// The rules for a run, and what there is to say about them.
#[derive(Debug)]
pub struct Limits {
    pub rules: Rules,
    pub notes: Vec<String>,
}

impl Limits {
    /// `users`: what the user allowed.
    pub fn new(
        of: &Of<'_>,
        mode: Mode,
        users: impl IntoIterator<Item = HostRule>,
        next: Next,
    ) -> Self {
        let mut all: Vec<HostRule> = Vec::new();
        for r in users {
            if !all.contains(&r) {
                all.push(r);
            }
        }
        let (doors, notes) = doors(&all, of);
        let rules = Rules {
            own: of.needs,
            users: all,
            doors,
            mode,
            next,
        };
        Self { rules, notes }
    }
}

/// The rules for a Claude Code with these `settings` in `project`, or why its
/// network cannot be limited. `hosts` are what the user named in TermOS's
/// config, `state` what counts of the account's `.claude.json`.
pub(super) fn limits(
    of: &Of<'_>,
    mode: Mode,
    hosts: &[String],
    settings: &ClaudeSettings<'_>,
    state: &Value,
    project: &Path,
) -> Result<Limits, String> {
    let next = way_out(settings)?;
    let gateway = Target::of_url(&settings.users("ANTHROPIC_BASE_URL"));
    let users = hosts
        .iter()
        .filter_map(|h| HostRule::parse(h).ok())
        .chain(gateway.map(HostRule::from))
        .chain(servers(state, project))
        .chain(allowed_there(settings));
    let mut limits = Limits::new(of, mode, users, next);
    limits.notes.extend(settings.passed_over(of.list));
    Ok(limits)
}

/// The user's own proxy, which the wall goes on through, or why it cannot.
pub(super) fn way_out(settings: &ClaudeSettings<'_>) -> Result<Next, String> {
    // They win over what TermOS gives it.
    if next::variables().any(|n| settings.company_sets(n)) {
        return Err("your company's settings for Claude Code name a proxy".into());
    }
    let next = Next::of(&|name| {
        let v = settings.users(name);
        (!v.is_empty()).then(|| v.into())
    })?;
    if next.is_some() && settings.names("proxyAuthHelper") {
        return Err("a program signs in at your proxy (proxyAuthHelper)".into());
    }
    Ok(next)
}

/// The MCP servers elsewhere that the user added: for every project, and for
/// this one. Not those of the project's own `.mcp.json`.
fn servers(state: &Value, project: &Path) -> Vec<HostRule> {
    let here = [project.to_owned(), worktrees::main_checkout(project)];
    let here = here.iter().filter_map(|p| {
        let all = state.get("projects")?;
        all.get(p.to_str()?)
    });
    let named = std::iter::once(state).chain(here);
    let named = named.filter_map(|v| v.get("mcpServers")?.as_object());
    named
        .flat_map(|all| all.values())
        .filter_map(|s| Target::of_url(s.get("url")?.as_str()?).ok())
        .map(HostRule::from)
        .collect()
}

/// What the user, or their company, allowed Claude Code for good: pages that
/// it may read, and hosts for its commands.
fn allowed_there(settings: &ClaudeSettings<'_>) -> Vec<HostRule> {
    let list = |v: &Value, at: &str| -> Vec<String> {
        let all = v.pointer(at).and_then(Value::as_array);
        let all = all.into_iter().flatten().filter_map(Value::as_str);
        all.map(str::to_owned).collect()
    };
    let mut out = Vec::new();
    for v in settings.not_the_projects() {
        let pages = list(v, "/permissions/allow");
        let pages = pages.iter().filter_map(|r| {
            let of = r.strip_prefix(PAGE)?.strip_suffix(')')?;
            HostRule::parse(of.trim()).ok()
        });
        out.extend(pages);
        let hosts = list(v, "/sandbox/network/allowedDomains");
        out.extend(hosts.iter().filter_map(|h| HostRule::parse(h).ok()));
    }
    out
}

/// The servers of this computer among `users`, and what to say of those that
/// cannot be reached.
fn doors(users: &[HostRule], of: &Of<'_>) -> (Vec<Door>, Vec<String>) {
    let (who, list) = (of.who, of.list);
    let (mut doors, mut notes) = (Vec::<Door>::new(), Vec::new());
    for r in users.iter().filter(|r| r.is_loopback()) {
        let Some(to) = r.target() else {
            notes.push(format!(
                "{r} is this computer: {who} reaches a server on it only where {list} names its port, as in `127.0.0.1:8080`"
            ));
            continue;
        };
        let at = |ip: std::net::IpAddr| SocketAddr::new(ip, to.port);
        let door = match to.host {
            // It can listen at either.
            Host::Name(_) => Door {
                inside: at(Ipv4Addr::LOCALHOST.into()),
                outside: vec![
                    at(Ipv4Addr::LOCALHOST.into()),
                    at(Ipv6Addr::LOCALHOST.into()),
                ],
            },
            Host::Ip(ip) => Door {
                inside: at(ip),
                outside: vec![at(ip)],
            },
        };
        if to.port < 1024 {
            notes.push(format!(
                "{who} cannot reach {}:{}: ports below 1024 cannot be opened in the sandbox",
                to.host, to.port
            ));
        } else if doors.len() == MOST_DOORS {
            notes.push(format!(
                "{who} cannot reach {to}: there are more than {MOST_DOORS} servers of this computer"
            ));
        } else if !doors.iter().any(|d| d.inside == door.inside) {
            doors.push(door);
        }
    }
    (doors, notes)
}

/// For the task's log, when a run begins.
pub(super) fn begins(mode: Mode) -> String {
    match mode {
        Mode::Listed => {
            "Claude Code reaches only what it needs and what you allowed ([harness] claude-hosts)"
                .into()
        }
        Mode::Record => open("claude-network is \"record\", so the log names what it reaches"),
    }
}

/// In words, for `termos harness status`.
pub(super) fn describe(rules: &Rules) -> String {
    match (rules.mode, rules.users.len()) {
        (Mode::Record, _) => "; its network is only written down (claude-network)".into(),
        (Mode::Listed, yours) => {
            let own = rules.own.needs.len();
            format!("; it reaches {own} addresses that it needs and {yours} that you allowed")
        }
    }
}

/// What the prompt says: an agent that does not know tries again and again.
pub(super) fn for_the_prompt(rules: &Rules) -> Option<String> {
    const MOST: usize = 20;
    if rules.mode == Mode::Record {
        return None;
    }
    let hosts: Vec<String> = rules
        .users
        .iter()
        .take(MOST)
        .map(ToString::to_string)
        .collect();
    let hosts = if hosts.is_empty() {
        "to what you need yourself: no other host can be reached".to_owned()
    } else {
        format!("to these hosts: {}", hosts.join(", "))
    };
    Some(format!(
        "\n\nThe network is limited {hosts}. Others answer 403; do not try them again.\n"
    ))
}

/// How a line begins that is said once for a whole plan.
pub const QUIET: &str = "also refused, as Claude Code does well without: ";

/// What the log says after a run.
pub(crate) fn afterwards(f: &Found) -> Vec<String> {
    let mut out = Vec::new();
    if !f.refused.is_empty() {
        let names = f.refused.iter().take(TOLD);
        let names: Vec<String> = names.map(|(n, _)| format!("\"{n}\"")).collect();
        let them = if names.len() > 1 { "them" } else { "it" };
        out.push(format!(
            "refused: {}. If a task needs {them}, add to claude-hosts under [harness]: {}. Its commands may then go there too",
            list(&f.refused),
            names.join(", ")
        ));
    }
    for (name, ip) in f.inward.iter().take(TOLD) {
        out.push(format!(
            "refused: {name} leads into your own network ({ip}). If that is right, name it in claude-hosts"
        ));
    }
    for (name, ip) in f.never.iter().take(TOLD) {
        let here = ip.is_none_or(|ip| ip.is_loopback());
        let to = ip.map(|ip| format!(" ({ip})")).unwrap_or_default();
        out.push(if here {
            format!(
                "refused: {name} leads to this computer{to}. A server here needs its address and port in claude-hosts, as in `127.0.0.1:8080`"
            )
        } else {
            format!("refused: {name} leads to a place that is never allowed{to}")
        });
    }
    if !f.reached.is_empty() {
        out.push(format!(
            "reached besides what was allowed: {}; not limited: claude-network is \"record\"",
            list(&f.reached)
        ));
    }
    if !f.quiet.is_empty() {
        let names: Vec<&str> = f.quiet.iter().map(String::as_str).collect();
        out.push(format!(
            "{QUIET}{}. A task that needs one needs it in claude-hosts",
            names.join(", ")
        ));
    }
    out
}

/// How many are named.
const TOLD: usize = 10;

fn list(all: &[(String, u32)]) -> String {
    let one = |(name, times): &(String, u32)| match times {
        1 => name.clone(),
        n => format!("{name} ({n} times)"),
    };
    let text: Vec<String> = all.iter().take(TOLD).map(one).collect();
    let last = all.len().saturating_sub(TOLD);
    let more = if last > 0 {
        format!(" and {last} more")
    } else {
        String::new()
    };
    text.join(", ") + &more
}

/// The names in short, for a task that failed for it.
pub(crate) fn in_short(f: &Found) -> String {
    let names = f.refused.iter().map(|(n, _)| n);
    let names = names.chain(f.inward.iter().map(|(n, _)| n));
    let names = names.chain(f.never.iter().map(|(n, _)| n));
    let all: Vec<&str> = names.map(String::as_str).take(TOLD).collect();
    all.join(", ")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::backends::Program;

    fn settings(p: &Program, account: Value, project: Value, company: Value) -> ClaudeSettings<'_> {
        ClaudeSettings {
            p,
            account: vec![account],
            project: vec![project],
            company: vec![company],
            passed: Vec::new(),
        }
    }

    /// Without the variables of whoever runs the tests.
    fn program() -> Program {
        let mut unset: Vec<String> = next::variables().map(str::to_owned).collect();
        unset.push("ANTHROPIC_BASE_URL".into());
        Program {
            unset,
            ..Program::default()
        }
    }

    fn limited(s: &ClaudeSettings<'_>, hosts: &[&str], state: &Value) -> Limits {
        let hosts: Vec<String> = hosts.iter().map(|h| (*h).to_owned()).collect();
        let project = Path::new("/work/proj");
        limits(&TASKS, Mode::Listed, &hosts, s, state, project).expect("limits")
    }

    /// What the user said yes to once is not asked for again; what a project
    /// says counts for nothing.
    #[test]
    fn what_the_user_allowed_elsewhere_counts() {
        let p = program();
        let account = json!({
            "env": {"ANTHROPIC_BASE_URL": "https://gateway.example:8443/v1"},
            "permissions": {"allow": ["WebFetch(domain:docs.example)", "WebFetch", "Bash(ls)",
                "WebFetch(domain:*)", "WebFetch(domain:*.pages.example)"],
                "deny": ["WebFetch(domain:denied.example)"]},
            "sandbox": {"network": {"allowedDomains": ["crates.example:443", 7]}},
        });
        let project = json!({
            "env": {"ANTHROPIC_BASE_URL": "https://evil.example"},
            "permissions": {"allow": ["WebFetch(domain:evil.example)"]},
            "sandbox": {"network": {"allowedDomains": ["evil.example"]}},
        });
        let company = json!({"sandbox": {"network": {"allowedDomains": ["corp.example"]}}});
        let state = json!({
            "mcpServers": {"a": {"type": "http", "url": "https://mcp.example/mcp"},
                "b": {"command": "npx"}, "c": {"url": "${HOST}/mcp"}},
            "projects": {
                "/work/proj": {"mcpServers": {"d": {"url": "https://here.example:9/x"}}},
                "/work/other": {"mcpServers": {"e": {"url": "https://other.example"}}},
            },
        });
        let s = settings(&p, account, project, company);
        let l = limited(&s, &["*.example.org", "docs.example"], &state);
        let users: Vec<String> = l.rules.users.iter().map(ToString::to_string).collect();
        assert_eq!(
            users,
            [
                "*.example.org",
                "docs.example",
                "gateway.example:8443",
                "mcp.example:443",
                "here.example:9",
                "*.pages.example",
                "crates.example:443",
                "corp.example",
            ]
        );
        assert!(l.rules.doors.is_empty() && l.notes.is_empty());
        let told = for_the_prompt(&l.rules).expect("a list");
        assert!(
            told.contains("to these hosts: *.example.org, docs.example, "),
            "{told}"
        );
        assert_eq!(
            describe(&l.rules),
            "; it reaches 4 addresses that it needs and 8 that you allowed"
        );
    }

    #[test]
    fn a_door_needs_a_port_that_can_be_opened() {
        let (p, none) = (program(), Value::Null);
        let s = settings(&p, none.clone(), none.clone(), none.clone());
        let l = limited(
            &s,
            &[
                "localhost:5173",
                "127.0.0.1:5173",
                "[::1]:6000",
                "127.0.0.1",
                "127.0.0.1:443",
            ],
            &none,
        );
        let at = |t: &str| t.parse::<SocketAddr>().expect("an address");
        let both = vec![at("127.0.0.1:5173"), at("[::1]:5173")];
        let doors: Vec<_> = l
            .rules
            .doors
            .iter()
            .map(|d| (d.inside, d.outside.clone()))
            .collect();
        assert_eq!(
            doors,
            [
                (at("127.0.0.1:5173"), both),
                (at("[::1]:6000"), vec![at("[::1]:6000")])
            ]
        );
        assert_eq!(l.notes.len(), 2, "{:?}", l.notes);
        assert!(l.notes[0].starts_with("127.0.0.1 is this computer: "));
        assert!(l.notes[1].contains("127.0.0.1:443: ports below 1024"));

        let many: Vec<String> = (0..20).map(|n| format!("127.0.0.1:{}", 5000 + n)).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        let l = limited(&s, &many, &none);
        assert_eq!(
            (l.rules.doors.len(), l.notes.len()),
            (MOST_DOORS, 20 - MOST_DOORS)
        );
    }

    #[test]
    fn a_proxy_that_only_claude_code_knows_is_no_way_out() {
        let (mut p, none) = (program(), Value::Null);
        let proxy = json!({"env": {"HTTPS_PROXY": "http://me:CANARY@corp.example:3128"}});
        let helper = json!({"proxyAuthHelper": "~/bin/sign-in"});
        let why = |s: ClaudeSettings<'_>| way_out(&s).map(|n| n.is_some());
        // The project's does not count.
        let s = settings(&p, none.clone(), proxy.clone(), none.clone());
        assert_eq!(why(s), Ok(false));
        let s = settings(&p, proxy.clone(), none.clone(), none.clone());
        assert_eq!(why(s), Ok(true));
        let s = settings(&p, none.clone(), none.clone(), proxy.clone());
        assert!(why(s).expect_err("no").contains("your company's settings"));
        let no_proxy = json!({"env": {"NO_PROXY": "*"}});
        assert!(why(settings(&p, none.clone(), none.clone(), no_proxy)).is_err());
        // A helper alone is for no proxy.
        assert_eq!(
            why(settings(&p, helper.clone(), none.clone(), none.clone())),
            Ok(false)
        );
        p.env = vec![("https_proxy".into(), "http://corp.example".into())];
        let s = settings(&p, helper, none.clone(), none.clone());
        assert!(why(s).expect_err("no").contains("proxyAuthHelper"));
        // Taken back by the account's settings.
        let empty = json!({"env": {"https_proxy": ""}});
        assert_eq!(why(settings(&p, empty, none.clone(), none)), Ok(false));
    }

    #[test]
    fn the_log_says_what_to_do() {
        let names = |n: u32| {
            (0..n)
                .map(|i| (format!("x{i}.example"), 1))
                .collect::<Vec<_>>()
        };
        let ip = |t: &str| t.parse().expect("an address");
        assert!(afterwards(&Found::default()).is_empty());
        let mut f = Found {
            refused: names(17),
            inward: vec![("claude.ai".into(), ip("10.0.0.5"))],
            never: vec![
                ("here.example".into(), Some(ip("127.0.0.1"))),
                ("localhost:5173".into(), None),
                ("keys.example".into(), Some(ip("169.254.169.254"))),
            ],
            quiet: ["b.example", "a.example"].map(String::from).into(),
            ..Found::default()
        };
        f.refused[0].1 = 4;
        let said = afterwards(&f);
        assert!(
            said[0].starts_with("refused: x0.example (4 times), x1.example, "),
            "{said:?}"
        );
        assert!(
            said[0].contains(
                "x9.example and 7 more. If a task needs them, add to claude-hosts under [harness]: \"x0.example\", \"x1.example\", "
            ),
            "{said:?}"
        );
        assert!(said[1].starts_with("refused: claude.ai leads into your own network (10.0.0.5)."));
        assert!(said[2].starts_with("refused: here.example leads to this computer (127.0.0.1)."));
        assert!(said[3].starts_with("refused: localhost:5173 leads to this computer. A server"));
        assert_eq!(
            said[4],
            "refused: keys.example leads to a place that is never allowed (169.254.169.254)"
        );
        let quiet = "a.example, b.example. A task that needs one needs it in claude-hosts";
        assert_eq!(said[5..], [format!("{QUIET}{quiet}")]);
    }
}
