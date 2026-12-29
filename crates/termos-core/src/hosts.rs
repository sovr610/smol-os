// SPDX-License-Identifier: GPL-3.0-or-later
//! Addresses on the network: as the user writes them in lists
//! ([`HostRule`]), and as a program asks for one ([`Target`]) (D-168).
//!
//! Both are read as strictly as they are compared. The system reads `127.1`,
//! `2130706433` and `0x7f.1` as 127.0.0.1, so what is no plain name and no
//! plain address is neither here.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// Not the name or the address of a host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("not the name of a host")]
pub struct NotAHost;

/// A host, in the one form in which it is compared: a name in small letters
/// without a final dot, or an address. IPv4 inside IPv6 is IPv4.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Host {
    Name(String),
    Ip(IpAddr),
}

impl Host {
    /// `example.com`, `192.0.2.1`, `[::1]` or `::1`.
    pub fn parse(text: &str) -> Result<Self, NotAHost> {
        let inside = text.strip_prefix('[').and_then(|t| t.strip_suffix(']'));
        if let Some(v6) = inside.or_else(|| text.contains(':').then_some(text)) {
            let ip: Ipv6Addr = v6.parse().map_err(|_| NotAHost)?;
            return Ok(Self::Ip(IpAddr::V6(ip).to_canonical()));
        }
        if let Ok(ip) = text.parse::<Ipv4Addr>() {
            return Ok(Self::Ip(ip.into()));
        }
        name(text).map(Self::Name)
    }

    /// Whether it means the computer that asks.
    pub fn is_loopback(&self) -> bool {
        match self {
            Self::Name(n) => n == "localhost" || n.ends_with(".localhost"),
            Self::Ip(ip) => ip.is_loopback(),
        }
    }
}

/// The name of a host, as it is compared.
fn name(text: &str) -> Result<String, NotAHost> {
    let text = text.strip_suffix('.').unwrap_or(text);
    let label = |l: &str| {
        (1..=63).contains(&l.len())
            && !l.starts_with('-')
            && l.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    };
    if text.len() > 253 || !text.split('.').all(label) {
        return Err(NotAHost);
    }
    let name = text.to_ascii_lowercase();
    // `inet_aton` would read it as an address, and no top-level domain is one.
    let last = name.rsplit('.').next().unwrap_or(&name);
    if last.starts_with("0x") || last.bytes().all(|b| b.is_ascii_digit()) {
        return Err(NotAHost);
    }
    Ok(name)
}

impl fmt::Display for Host {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Name(n) => f.write_str(n),
            Self::Ip(IpAddr::V4(ip)) => ip.fmt(f),
            Self::Ip(IpAddr::V6(ip)) => write!(f, "[{ip}]"),
        }
    }
}

/// Where a program wants to go.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Target {
    pub host: Host,
    pub port: u16,
}

impl Target {
    pub fn parse(host: &str, port: u16) -> Result<Self, NotAHost> {
        let host = Host::parse(host)?;
        (port != 0).then_some(Self { host, port }).ok_or(NotAHost)
    }

    /// `HOST:PORT`, or `HOST` where there is a usual port. An IPv6 address
    /// needs its brackets; a user's name (`me@host`) is refused.
    pub fn of_authority(text: &str, usual: Option<u16>) -> Result<Self, NotAHost> {
        let (host, port) = split_port(text)?;
        Self::parse(host, port.or(usual).ok_or(NotAHost)?)
    }

    /// The server of an `http`, `https`, `ws` or `wss` address.
    pub fn of_url(url: &str) -> Result<Self, NotAHost> {
        let (scheme, rest) = url.trim().split_once("://").ok_or(NotAHost)?;
        let usual = match scheme.to_ascii_lowercase().as_str() {
            "http" | "ws" => 80,
            "https" | "wss" => 443,
            _ => return Err(NotAHost),
        };
        let end = rest.find(['/', '\\', '?', '#']).unwrap_or(rest.len());
        Self::of_authority(&rest[..end], Some(usual))
    }
}

/// With its port only where that is not one of the web's.
impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.port {
            80 | 443 => self.host.fmt(f),
            port => write!(f, "{}:{port}", self.host),
        }
    }
}

/// `HOST[:PORT]`, not yet looked at.
fn split_port(text: &str) -> Result<(&str, Option<u16>), NotAHost> {
    let after = text.rfind(']').map_or(0, |i| i + 1);
    let Some(colon) = text[after..].find(':').map(|i| after + i) else {
        return Ok((text, None));
    };
    let digits = &text[colon + 1..];
    // `parse` alone would also take `+80`.
    if !digits.bytes().all(|b| b.is_ascii_digit()) || digits.starts_with('0') {
        return Err(NotAHost);
    }
    let port = digits.parse().map_err(|_| NotAHost)?;
    Ok((&text[..colon], Some(port)))
}

/// An entry of a list: `example.com`, `*.example.com` (that domain and all
/// below it), `192.0.2.1` or `[2001:db8::1]`, each with or without `:PORT`.
/// Without a port it means every one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostRule {
    host: Host,
    below: bool,
    port: Option<u16>,
}

impl HostRule {
    pub fn parse(text: &str) -> Result<Self, NotAHost> {
        let (host, port) = split_port(text)?;
        let (host, below) = match host.strip_prefix("*.") {
            Some(base) => (Host::Name(name(base)?), true),
            None => (Host::parse(host)?, false),
        };
        Ok(Self { host, below, port })
    }

    pub fn covers(&self, to: &Target) -> bool {
        if self.port.is_some_and(|p| p != to.port) {
            return false;
        }
        match (&self.host, &to.host) {
            (Host::Name(base), Host::Name(n)) if self.below => n
                .strip_suffix(base.as_str())
                .is_some_and(|front| front.is_empty() || front.ends_with('.')),
            (rule, host) => !self.below && rule == host,
        }
    }

    /// Whether it means the computer that asks.
    pub fn is_loopback(&self) -> bool {
        self.host.is_loopback()
    }

    /// The one server that it names, where it names one.
    pub fn target(&self) -> Option<Target> {
        let (host, port) = (self.host.clone(), self.port?);
        (!self.below).then_some(Target { host, port })
    }
}

/// The server alone, whatever its port.
impl From<Target> for HostRule {
    fn from(t: Target) -> Self {
        Self {
            host: t.host,
            below: false,
            port: Some(t.port),
        }
    }
}

impl fmt::Display for HostRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.below {
            f.write_str("*.")?;
        }
        self.host.fmt(f)?;
        self.port.map_or(Ok(()), |p| write!(f, ":{p}"))
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn to(host: &str, port: u16) -> Target {
        Target::parse(host, port).unwrap_or_else(|_| panic!("{host} is a host"))
    }

    /// The system takes each of the numbers for an address of its own making.
    #[test]
    fn names_that_are_numbers_are_refused() {
        for text in [
            "127.1",
            "2130706433",
            "0x7f.1",
            "0x7f000001",
            "0x7f",
            "1.2.3.0X4",
            "017700000001",
            "0177.0.0.1",
            "1.2.3.4.5",
            "256.1.1.1",
            "example.1",
            "127.1.",
        ] {
            assert_eq!(Host::parse(text), Err(NotAHost), "{text}");
            assert_eq!(HostRule::parse(text), Err(NotAHost), "{text}");
        }
        for text in ["1password.com", "0x0.st", "x1", "3.example.com"] {
            assert_eq!(Host::parse(text), Ok(Host::Name(text.into())));
        }
    }

    #[test]
    fn a_host_has_one_form() {
        assert_eq!(to("Example.COM.", 443), to("example.com", 443));
        assert_eq!(to("[::ffff:10.0.0.5]", 80), to("10.0.0.5", 80));
        assert_eq!(to("::1", 80), to("[0:0::1]", 80));
        for text in [
            "",
            ".",
            "a..b",
            "-x.org",
            "a b",
            "a/b",
            "a@b",
            "*",
            "*.x",
            "bücher.example",
            "[::1",
            "::1]",
            "[127.0.0.1]",
            "[fe80::1%eth0]",
            "a\n",
            "a\0b",
            "example.com..",
        ] {
            assert_eq!(Host::parse(text), Err(NotAHost), "{text:?}");
        }
        let long = "a.".repeat(127);
        assert!(Host::parse(&long).is_ok());
        assert!(Host::parse(&format!("{long}bc")).is_err());
        assert!(Host::parse(&"a".repeat(64)).is_err());
        for (text, own) in [
            ("localhost", true),
            ("a.LOCALHOST.", true),
            ("127.9.9.9", true),
            ("::1", true),
            ("::ffff:127.0.0.1", true),
            ("notlocalhost", false),
            ("localhost.example.com", false),
        ] {
            assert_eq!(to(text, 80).host.is_loopback(), own, "{text}");
        }
    }

    #[test]
    fn targets_are_read_from_addresses() {
        let of = Target::of_authority;
        assert_eq!(of("a.example:8443", None), Ok(to("a.example", 8443)));
        assert_eq!(of("[::1]:443", None), Ok(to("::1", 443)));
        assert_eq!(of("a.example", Some(80)), Ok(to("a.example", 80)));
        for text in [
            "a.example",
            "a.example:",
            "a.example:0",
            "a.example:+80",
            "a.example:080",
            "a.example:65536",
            "a.example:80:80",
            "me@a.example:80",
            "::1:80",
            "[::1]80",
            "[::1]x:80",
            ":80",
        ] {
            assert_eq!(of(text, None), Err(NotAHost), "{text}");
        }
        for (url, want) in [
            (
                "https://mcp.example.com/mcp?x=1",
                to("mcp.example.com", 443),
            ),
            ("http://127.0.0.1:8771", to("127.0.0.1", 8771)),
            ("HTTP://[::1]:9/", to("::1", 9)),
            ("wss://a.example#x", to("a.example", 443)),
        ] {
            assert_eq!(Target::of_url(url), Ok(want), "{url}");
        }
        for url in [
            "a.example",
            "file:///etc",
            "https://",
            "https://${HOST}/mcp",
            "https://good.example\\@evil.example/",
            "https://good.example@evil.example/",
        ] {
            let got = Target::of_url(url);
            assert_ne!(got, Ok(to("evil.example", 443)), "{url}");
            if !url.contains('\\') {
                assert_eq!(got, Err(NotAHost), "{url}");
            }
        }
        assert_eq!(to("a.example", 443).to_string(), "a.example");
        assert_eq!(to("a.example", 8443).to_string(), "a.example:8443");
        assert_eq!(to("::1", 8443).to_string(), "[::1]:8443");
    }

    #[test]
    fn a_rule_covers_what_it_says() {
        for (rule, host, port, covers) in [
            ("example.com", "example.com", 443, true),
            ("example.com", "EXAMPLE.com.", 9999, true),
            ("example.com", "a.example.com", 443, false),
            ("example.com:8443", "example.com", 8443, true),
            ("example.com:8443", "example.com", 443, false),
            ("*.example.com", "a.b.example.com", 443, true),
            ("*.example.com", "example.com", 443, true),
            ("*.example.com", "badexample.com", 443, false),
            ("*.example.com", "example.com.evil.org", 443, false),
            ("*.example.com:80", "a.example.com", 443, false),
            ("10.0.0.5", "10.0.0.5", 22, true),
            ("10.0.0.5", "::ffff:10.0.0.5", 22, true),
            ("[::1]:80", "::1", 80, true),
            ("[2001:db8::1]", "2001:db8:0::1", 443, true),
            ("10.0.0.5", "10.0.0.50", 22, false),
        ] {
            let r = HostRule::parse(rule).unwrap_or_else(|_| panic!("{rule}"));
            assert_eq!(r.covers(&to(host, port)), covers, "{rule} {host}:{port}");
        }
        for text in [
            "*",
            "*.",
            "*.*.x",
            "a.*",
            "*.127.1",
            "*.10.0.0.1",
            "https://example.com",
            "example.com/x",
            "example.com:*",
            "",
        ] {
            assert_eq!(HostRule::parse(text), Err(NotAHost), "{text}");
        }
    }

    proptest! {
        #[test]
        fn what_is_written_is_read_again(text in "[a-z0-9.*:\\[\\]-]{0,24}") {
            if let Ok(r) = HostRule::parse(&text) {
                prop_assert_eq!(HostRule::parse(&r.to_string()), Ok(r));
            }
        }
    }
}
