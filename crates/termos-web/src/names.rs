// SPDX-License-Identifier: GPL-3.0-or-later
//! By which names TermOS answers, and to whom (D-184).
//!
//! A page on the web can make a browser ask this computer, and can have a name
//! of its own lead here. So only known names count in `Host`, and what
//! changes something or opens the screen has to come from TermOS's own page.

use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};

/// `name:port` or `[v6]:port` without the port, in lower case.
fn host_of(authority: &str) -> String {
    let a = authority.trim();
    let name = match a.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or_default(),
        None => a.split(':').next().unwrap_or_default(),
    };
    name.trim_end_matches('.').to_ascii_lowercase()
}

/// Whether this computer's own browser asks: cookies then need no TLS.
pub fn is_loopback(authority: &str) -> bool {
    let host = host_of(authority);
    host == "localhost" || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// Whether `Host: authority` is a name of ours. An address is none that
/// somebody else could have given us, and no stranger can name anything in
/// `.ts.net` or `.local`.
pub fn is_ours(authority: &str, names: &[String]) -> bool {
    let host = host_of(authority);
    if host.is_empty() {
        return false;
    }
    is_loopback(authority)
        || host.parse::<IpAddr>().is_ok()
        || host.ends_with(".ts.net")
        || host.ends_with(".local")
        || names.iter().any(|n| host_of(n) == host)
}

/// Whether a request with this `Origin` comes from the page at `authority`.
///
/// - Without TLS anybody in between could have written the page, so it counts
///   only on this computer itself.
/// - A web server in front may ask under another name than the browser did:
///   then the browser's has to be one of `names`, with its port where it is not
///   the usual one.
pub fn is_same_origin(origin: Option<&str>, authority: &str, names: &[String]) -> bool {
    let Some(origin) = origin else { return false };
    let (from, tls) = match (
        origin.strip_prefix("https://"),
        origin.strip_prefix("http://"),
    ) {
        (Some(from), _) => (from, true),
        (_, Some(from)) => (from, false),
        _ => return false,
    };
    if from.contains('/') || (!tls && !is_loopback(from)) {
        return false;
    }
    let usual = |a: &str| a.strip_suffix(":443").unwrap_or(a).to_ascii_lowercase();
    usual(from) == usual(authority) || (tls && names.iter().any(|n| usual(n) == usual(from)))
}

/// Whether `ip` is in a network at home: nobody from the internet has such
/// an address.
pub fn is_at_home(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => ip.is_private() || ip.is_link_local() || ip.is_loopback(),
        IpAddr::V6(ip) => ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local(),
    }
}

/// This computer's address at home, where it has one. Nothing is sent: the
/// system only says which address it would use.
pub fn home_address() -> Option<IpAddr> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket
        .connect(SocketAddr::from((Ipv4Addr::new(192, 0, 2, 1), 9)))
        .ok()?;
    let ip = socket.local_addr().ok()?.ip();
    (is_at_home(ip) && !ip.is_loopback()).then_some(ip)
}

/// What a browser calls itself, in a few words: "iPhone, Safari".
pub fn device_name(user_agent: &str) -> String {
    let has = |s: &str| user_agent.contains(s);
    let first = |of: &[(&str, &'static str)]| of.iter().find(|(k, _)| has(k)).map(|(_, n)| *n);
    let on = first(&[
        ("iPhone", "iPhone"),
        ("iPad", "iPad"),
        ("Android", "Android"),
        ("CrOS", "Chromebook"),
        ("Windows", "Windows"),
        ("Macintosh", "Mac"),
        ("Linux", "Linux"),
    ]);
    let with = first(&[
        ("Edg", "Edge"),
        ("Firefox", "Firefox"),
        ("FxiOS", "Firefox"),
        ("CriOS", "Chrome"),
        ("Chrome", "Chrome"),
        ("Safari", "Safari"),
    ]);
    match (on, with) {
        (Some(a), Some(b)) => format!("{a}, {b}"),
        (Some(a), None) | (None, Some(a)) => a.to_owned(),
        (None, None) => "a browser".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_our_names_count() {
        let names = vec!["termos.example.org".to_owned()];
        for ours in [
            "localhost:8722",
            "127.0.0.1:8722",
            "[::1]:8722",
            "192.168.1.4:8723",
            "box.tail1234.ts.net",
            "box.local:8723",
            "TermOS.example.org",
            "termos.example.org.:443",
        ] {
            assert!(is_ours(ours, &names), "{ours}");
        }
        for other in [
            "",
            "evil.example",
            "localhost.evil.example",
            "ts.net.evil.example",
            "xts.net",
            "127.0.0.1.evil.example",
            "[",
        ] {
            assert!(!is_ours(other, &names), "{other}");
        }
        assert!(is_loopback("LOCALHOST:1") && is_loopback("127.0.0.9"));
        assert!(!is_loopback("10.0.0.1") && !is_loopback("box.ts.net"));
    }

    #[test]
    fn only_our_page_may_ask() {
        let names = vec!["termos.example.org".to_owned()];
        let same = |o, a| is_same_origin(o, a, &names);
        assert!(same(Some("https://box.ts.net"), "box.ts.net"));
        assert!(same(Some("http://localhost:8722"), "localhost:8722"));
        // Behind a web server that asks by the address.
        assert!(same(Some("https://termos.example.org"), "127.0.0.1:8722"));
        assert!(!same(None, "box.ts.net"));
        assert!(!same(Some("null"), "box.ts.net"));
        assert!(!same(Some("https://evil.example"), "box.ts.net"));
        assert!(!same(Some("http://localhost:3000"), "localhost:8722"));
        assert!(!same(Some("https://box.ts.net/x"), "box.ts.net/x"));
        // What came without TLS could be anybody's, and so could another port.
        assert!(!same(Some("http://box.ts.net"), "box.ts.net"));
        assert!(!same(Some("http://192.168.1.4:8723"), "192.168.1.4:8723"));
        assert!(!same(Some("http://termos.example.org"), "127.0.0.1:8722"));
        assert!(!same(
            Some("https://termos.example.org:9999"),
            "127.0.0.1:8722"
        ));
        assert!(same(
            Some("https://termos.example.org"),
            "termos.example.org:443"
        ));
    }

    #[test]
    fn strangers_are_not_at_home() {
        let home = |s: &str| is_at_home(s.parse().expect("address"));
        assert!(home("192.168.1.2") && home("10.1.2.3") && home("172.16.0.1"));
        assert!(home("fe80::1") && home("fd00::1") && home("::ffff:192.168.1.2"));
        assert!(!home("8.8.8.8") && !home("100.64.0.1") && !home("2001:db8::1"));
        assert!(!home("172.32.0.1") && !home("::ffff:8.8.8.8"));
    }

    #[test]
    fn browsers_have_short_names() {
        let safari = "Mozilla/5.0 (iPhone; CPU iPhone OS 19_0 like Mac OS X) AppleWebKit/605 Version/19.0 Mobile/15E148 Safari/604.1";
        assert_eq!(device_name(safari), "iPhone, Safari");
        let edge = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Chrome/140.0 Safari/537.36 Edg/140.0";
        assert_eq!(device_name(edge), "Windows, Edge");
        assert_eq!(device_name("\u{1b}[31mcurl"), "a browser");
    }
}
