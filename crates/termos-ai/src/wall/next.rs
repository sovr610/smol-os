// SPDX-License-Identifier: GPL-3.0-or-later
//! The proxy that the user's own connections go through, a company's for
//! example: the wall goes on through the same one.

use http::{HeaderValue, Uri};
use hyper_util::client::proxy::matcher::Matcher;
use secrecy::{ExposeSecret as _, SecretString};
use termos_core::hosts::Target;

/// Which connections go on through a proxy. The password is in the matcher
/// alone, which leaves it out of `Debug`, and marked as one there.
#[derive(Debug)]
pub struct Next(Option<Matcher>);

/// The next proxy for one connection.
#[derive(Debug)]
pub struct Hop {
    pub at: Target,
    /// `Proxy-Authorization`.
    pub sign_in: Option<HeaderValue>,
}

/// For connections with encryption, in Claude Code's order: it takes the
/// proxy for the others where there is none for these.
const HTTPS: &[&str] = &[
    "https_proxy",
    "HTTPS_PROXY",
    "all_proxy",
    "ALL_PROXY",
    "http_proxy",
    "HTTP_PROXY",
];
const HTTP: &[&str] = &["http_proxy", "HTTP_PROXY", "all_proxy", "ALL_PROXY"];
const NONE: &[&str] = &["no_proxy", "NO_PROXY"];

/// The variables that say it.
pub fn variables() -> impl Iterator<Item = &'static str> {
    HTTPS.iter().chain(NONE).copied()
}

impl Next {
    /// The one that `get`, the user's variables, names; or why the wall cannot
    /// go on through it.
    pub fn of(get: &dyn Fn(&str) -> Option<SecretString>) -> Result<Self, String> {
        let first = |names: &[&'static str]| {
            let set = |n: &&'static str| {
                let v = get(n)?;
                (!v.expose_secret().trim().is_empty()).then_some((*n, v))
            };
            names.iter().find_map(set)
        };
        let (https, http) = (first(HTTPS), first(HTTP));
        if https.is_none() && http.is_none() {
            return Ok(Self(None));
        }
        for (name, value) in https.iter().chain(&http) {
            usable(name, value.expose_secret().trim())?;
        }
        let text = |v: Option<(_, SecretString)>| {
            let v = v.map(|(_, v)| v.expose_secret().trim().to_owned());
            v.unwrap_or_default()
        };
        // With spaces between them, too, as Claude Code takes it.
        let no = text(first(NONE));
        let no = no.split([' ', ',']).filter(|n| !n.is_empty());
        // `*.corp.example`, as Go and others read it. The matcher would take it
        // for a name.
        let no = no.map(|n| n.strip_prefix("*.").unwrap_or(n));
        let no = no.collect::<Vec<_>>().join(",");
        let made = Matcher::builder().https(text(https)).http(text(http));
        Ok(Self(Some(made.no(no).build())))
    }

    /// Whether there is one at all.
    pub fn is_some(&self) -> bool {
        self.0.is_some()
    }

    /// The proxy for `to`, if its connections go through one.
    pub(super) fn hop(&self, to: &Target, encrypted: bool) -> Option<Hop> {
        let scheme = if encrypted { "https" } else { "http" };
        let uri = format!("{scheme}://{}:{}/", to.host, to.port);
        let got = self.0.as_ref()?.intercept(&uri.parse().ok()?)?;
        Some(Hop {
            at: server(got.uri())?,
            sign_in: got.basic_auth().cloned(),
        })
    }
}

fn server(uri: &Uri) -> Option<Target> {
    Target::parse(uri.host()?, uri.port_u16().unwrap_or(80)).ok()
}

/// Whether the wall can go on through the proxy `value` of the variable
/// `name`. The answer has nothing of it, as there can be a password in it.
fn usable(name: &str, value: &str) -> Result<(), String> {
    let scheme = value.split_once("://").map(|(s, _)| s.to_ascii_lowercase());
    match scheme.as_deref() {
        None | Some("http") => {}
        Some(kind @ ("https" | "socks4" | "socks4a" | "socks5" | "socks5h")) => {
            return Err(format!(
                "{name} names a `{kind}://` proxy, and TermOS goes on through `http://` ones only"
            ));
        }
        Some(_) => return Err(unread(name)),
    }
    // What the matcher cannot read, it would leave out without a word.
    let one = Matcher::builder().all(value.to_owned()).build();
    let anywhere = Uri::from_static("http://a.invalid/");
    let read = one.intercept(&anywhere).and_then(|p| server(p.uri()));
    read.map(drop).ok_or_else(|| unread(name))
}

fn unread(name: &str) -> String {
    format!("the proxy that {name} names cannot be read")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn next(vars: &[(&str, &str)]) -> Result<Next, String> {
        Next::of(&|n| {
            let v = vars.iter().find(|(k, _)| *k == n);
            v.map(|(_, v)| (*v).into())
        })
    }

    fn hop(n: &Next, to: &str, encrypted: bool) -> Option<String> {
        let to = Target::of_authority(to, None).expect("a target");
        let h = n.hop(&to, encrypted)?;
        Some(format!("{}:{}", h.at.host, h.at.port))
    }

    #[test]
    fn the_users_variables_say_which_one() {
        let n = next(&[]).expect("none");
        assert_eq!(hop(&n, "a.example:443", true), None);
        assert!(
            hop(
                &next(&[("HTTPS_PROXY", " ")]).expect("none"),
                "a.example:443",
                true
            )
            .is_none()
        );

        let n = next(&[
            ("https_proxy", ""),
            ("HTTPS_PROXY", "http://one.example:3128"),
            ("HTTP_PROXY", "two.example:81"),
            (
                "NO_PROXY",
                "corp.example .local 10.0.0.0/8,::1 *.own.example",
            ),
        ])
        .expect("usable");
        let one = Some("one.example:3128".to_owned());
        assert_eq!(hop(&n, "a.example:443", true), one);
        assert_eq!(
            hop(&n, "a.example:80", false),
            Some("two.example:81".into())
        );
        for direct in [
            "corp.example:443",
            "x.corp.example:443",
            "a.local:443",
            "git.own.example:443",
            "10.1.2.3:443",
            "[::1]:443",
        ] {
            assert_eq!(hop(&n, direct, true), None, "{direct}");
        }
        // As Claude Code: also for what is encrypted. Not the other way.
        let n = next(&[("http_proxy", "http://127.0.0.1")]).expect("usable");
        assert_eq!(hop(&n, "a.example:443", true), Some("127.0.0.1:80".into()));
        let n = next(&[("HTTPS_PROXY", "http://one.example:3128")]).expect("usable");
        assert_eq!(hop(&n, "a.example:80", false), None);
        let n = next(&[("ALL_PROXY", "http://one.example:3128")]).expect("usable");
        assert_eq!(hop(&n, "a.example:80", false), one);
    }

    #[test]
    fn a_password_is_in_no_debug() {
        let n = next(&[("HTTPS_PROXY", "http://me:CANARY@one.example:3128")]).expect("usable");
        let to = Target::parse("a.example", 443).expect("a host");
        let h = n.hop(&to, true).expect("a proxy");
        let sent = h.sign_in.as_ref().expect("a sign-in");
        assert_eq!(sent.as_bytes(), b"Basic bWU6Q0FOQVJZ");
        for shown in [format!("{n:?}"), format!("{h:?}")] {
            for secret in ["CANARY", "bWU6", "me:"] {
                assert!(!shown.contains(secret), "{shown}");
            }
        }
        // Nor in the reasons.
        for bad in [
            "https://me:CANARY@one.example",
            "socks5://me:CANARY@one.example",
            "me:CANARY://x",
            "http://me:CANARY@",
            "http://me:CAN ARY@one.example",
            "http://me:CANARY@127.1:80",
        ] {
            let why = next(&[("ALL_PROXY", bad)]).expect_err(bad);
            assert!(!why.contains("CAN") && why.contains("ALL_PROXY"), "{why}");
        }
    }
}
