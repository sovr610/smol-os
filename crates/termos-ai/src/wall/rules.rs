// SPDX-License-Identifier: GPL-3.0-or-later
//! Which addresses a program behind the wall reaches, and what is kept about
//! the others.

use std::collections::BTreeSet;
use std::net::{IpAddr, SocketAddr};
use std::sync::Mutex;

use futures_util::future::BoxFuture;
use termos_core::hosts::{HostRule, Target};

use super::lists::List;
use super::next::Next;
use super::place::Place;

/// What happens with an address that is in no list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// It is refused, unless somebody who is asked says yes ([`Asks`]).
    Listed,
    /// It is reached, and written down.
    Record,
}

/// A port in the sandbox that is one of this computer's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Door {
    /// Where programs in the sandbox find it.
    pub inside: SocketAddr,
    /// Where it leads: the first of them that answers.
    pub outside: Vec<SocketAddr>,
}

/// What a program may reach.
#[derive(Debug)]
pub struct Rules {
    /// What it needs itself.
    pub own: List,
    /// What the user wrote or allowed: also in their own network.
    pub users: Vec<HostRule>,
    pub doors: Vec<Door>,
    pub mode: Mode,
    pub next: Next,
}

/// Asks somebody about an address in no list.
pub trait Asks: Send + Sync {
    /// `leads_to`: it is in the user's own network, there. A name is asked for
    /// before that is known, and then once more. A yes is for that address.
    fn ask<'a>(&'a self, to: &'a Target, leads_to: Option<IpAddr>) -> BoxFuture<'a, Said>;
}

/// What they said.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Said {
    Yes,
    /// With what the program is told, after the address; else that it is not
    /// allowed.
    No(Option<&'static str>),
}

/// Where nobody watches: always no.
#[derive(Debug, Clone, Copy)]
pub struct Nobody;

impl Asks for Nobody {
    fn ask<'a>(&'a self, _: &'a Target, _: Option<IpAddr>) -> BoxFuture<'a, Said> {
        Box::pin(std::future::ready(Said::No(None)))
    }
}

/// Why an address is not reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum No {
    /// It is in no list.
    Unlisted,
    /// Telemetry, or a look for updates.
    Quiet,
    /// It leads into the user's own network, and nobody allowed that.
    Inward(IpAddr),
    /// It leads to a place that no list opens.
    Never(Option<IpAddr>),
}

impl Rules {
    /// What the lists say about `to`, before anybody looks its name up.
    pub(super) fn says(&self, to: &Target) -> Listed {
        // Of the user's first: it lets it into their own network.
        if self.users.iter().any(|r| r.covers(to)) {
            Listed::Users
        } else if self.own.needs(to) {
            Listed::Own
        } else if self.own.is_quiet(to) {
            Listed::Quiet
        } else {
            Listed::Nowhere
        }
    }

    /// The door for `to`, where that is one: some programs ask the proxy for
    /// it instead of going through it.
    pub(super) fn door(&self, to: &Target) -> Option<&Door> {
        use termos_core::hosts::Host;
        let at = |d: &&Door| match to.host {
            Host::Ip(ip) => d.inside == SocketAddr::new(ip, to.port),
            Host::Name(_) => {
                to.host.is_loopback() && d.inside.port() == to.port && d.inside.is_ipv4()
            }
        };
        self.doors.iter().find(at)
    }
}

/// In which list an address is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Listed {
    Users,
    Own,
    Quiet,
    Nowhere,
}

/// What `places` of a name come to, all of them together: one bad one is
/// enough. `inward`: the user's own network is allowed.
pub(super) fn judge(places: &[(IpAddr, Place)], inward: bool) -> Result<(), No> {
    // The same one each time: a name's addresses come in any order.
    let at = |all: &[Place]| {
        let there = places.iter().filter(|(_, p)| all.contains(p));
        there.map(|(ip, _)| *ip).min()
    };
    if let Some(ip) = at(&[Place::Never]) {
        return Err(No::Never(Some(ip)));
    }
    match at(&[Place::Private, Place::Mine]) {
        Some(ip) if !inward => Err(No::Inward(ip)),
        _ => Ok(()),
    }
}

/// The most addresses that are kept: a program can make up any number.
pub const MOST: usize = 100;

/// What was refused, and what was reached beside the lists.
#[derive(Debug, Default)]
pub struct Seen(Mutex<Found>);

/// Addresses are as [`Target`] shows them, in the order in which they came.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Found {
    /// Refused as they are in no list, and how often.
    pub refused: Vec<(String, u32)>,
    /// Refused for where they lead.
    pub inward: Vec<(String, IpAddr)>,
    pub never: Vec<(String, Option<IpAddr>)>,
    /// Refused, though Claude Code itself asks for them at every start: it
    /// does well without.
    pub quiet: BTreeSet<String>,
    /// Reached, though in no list ([`Mode::Record`]).
    pub reached: Vec<(String, u32)>,
}

impl Found {
    /// Whether something was refused that not every start asks for.
    pub fn any_refused(&self) -> bool {
        !(self.refused.is_empty() && self.inward.is_empty() && self.never.is_empty())
    }

    /// How many hosts were refused.
    fn told(&self) -> usize {
        self.refused.len() + self.quiet.len() + self.inward.len() + self.never.len()
    }

    fn room(&self) -> bool {
        let kept = self.refused.len() + self.inward.len() + self.never.len() + self.reached.len();
        kept < MOST
    }
}

impl Seen {
    pub(super) fn refused(&self, to: &Target, why: No) {
        let Ok(mut f) = self.0.lock() else { return };
        let name = to.to_string();
        let before = f.told();
        // A name can be made to carry anything.
        let line = termos_core::redact::title(&name);
        match why {
            // There are only a few.
            No::Quiet => {
                f.quiet.insert(name);
            }
            No::Unlisted => {
                let at = f.refused.iter().position(|(n, _)| *n == name);
                match at {
                    Some(i) => f.refused[i].1 += 1,
                    None if f.room() => f.refused.push((name, 1)),
                    None => {}
                }
            }
            No::Inward(ip) => {
                if !f.inward.iter().any(|(n, _)| *n == name) && f.room() {
                    f.inward.push((name, ip));
                }
            }
            No::Never(ip) => {
                if !f.never.iter().any(|(n, _)| *n == name) && f.room() {
                    f.never.push((name, ip));
                }
            }
        }
        // Each once: many programs show only "403".
        if f.told() > before {
            tracing::info!("the network of a sandbox: refused {line}");
        }
    }

    pub(super) fn reached(&self, to: &Target) {
        let Ok(mut f) = self.0.lock() else { return };
        let name = to.to_string();
        match f.reached.iter().position(|(n, _)| *n == name) {
            Some(i) => f.reached[i].1 += 1,
            None if f.room() => f.reached.push((name, 1)),
            None => {}
        }
    }

    pub fn found(&self) -> Found {
        self.0.lock().map(|f| f.clone()).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::super::lists::CLAUDE;
    use super::*;

    fn to(text: &str) -> Target {
        Target::of_authority(text, Some(443)).expect("a target")
    }

    #[test]
    fn the_users_list_counts_first() {
        let rules = Rules {
            own: CLAUDE,
            users: ["*.example.com", "api.github.com:443"]
                .map(|r| HostRule::parse(r).expect("a rule"))
                .to_vec(),
            doors: Vec::new(),
            mode: Mode::Listed,
            next: Next::of(&|_| None).expect("none"),
        };
        for (text, listed) in [
            ("a.example.com:22", Listed::Users),
            ("api.github.com", Listed::Users),
            ("api.github.com:80", Listed::Quiet),
            ("api.anthropic.com", Listed::Own),
            ("api.anthropic.com:8443", Listed::Nowhere),
            ("github.com", Listed::Nowhere),
        ] {
            assert_eq!(rules.says(&to(text)), listed, "{text}");
        }
    }

    #[test]
    fn one_bad_address_is_enough() {
        let ip = |t: &str| t.parse::<IpAddr>().expect("an address");
        let (good, own, bad) = (ip("192.0.2.1"), ip("10.0.0.5"), ip("127.0.0.1"));
        let all = [
            (good, Place::Public),
            (own, Place::Private),
            (bad, Place::Never),
        ];
        assert_eq!(judge(&all[..1], false), Ok(()));
        assert_eq!(judge(&all[..2], false), Err(No::Inward(own)));
        assert_eq!(judge(&all[..2], true), Ok(()));
        assert_eq!(judge(&all, true), Err(No::Never(Some(bad))));
        assert_eq!(judge(&[(own, Place::Mine)], false), Err(No::Inward(own)));
    }

    #[test]
    fn what_is_kept_has_an_end() {
        let seen = Seen::default();
        assert!(!seen.found().any_refused());
        for _ in 0..4 {
            seen.refused(&to("crates.io"), No::Unlisted);
        }
        seen.refused(&to("crates.io:80"), No::Unlisted);
        for n in 0..2 * MOST {
            seen.refused(&to(&format!("x{n}.example")), No::Unlisted);
            seen.refused(&to(&format!("y{n}.example")), No::Never(None));
            seen.reached(&to(&format!("z{n}.example")));
        }
        let f = seen.found();
        assert_eq!(f.refused[0], ("crates.io".into(), 5));
        assert_eq!(f.refused.len() + f.never.len() + f.reached.len(), MOST);
        assert!(f.any_refused());
        let quiet = Seen::default();
        quiet.refused(&to("api.github.com"), No::Quiet);
        let f = quiet.found();
        assert!(f.quiet.contains("api.github.com") && !f.any_refused());
    }
}
