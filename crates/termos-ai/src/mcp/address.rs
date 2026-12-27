// SPDX-License-Identifier: GPL-3.0-or-later
//! Which addresses of MCP servers and their services TermOS asks or opens
//! (D-161): what a server says about itself is only a claim.

use reqwest::Url;

/// `localhost`, `127.0.0.1`, `[::1]` and the like.
pub(super) fn is_loopback(url: &Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Whether nobody on the way can read what goes to `url`: https, or http on
/// this computer.
pub(super) fn is_private(url: &Url) -> bool {
    match url.scheme() {
        "https" => url.host_str().is_some(),
        "http" => is_loopback(url),
        _ => false,
    }
}

/// An address for the user's browser: as it is shown and opened, or why not.
/// It is ASCII only, so no letter in it can pass for another.
pub(super) fn to_open(url: &str) -> Result<Url, String> {
    let bad = |why: &str| Err(format!("{why}, so TermOS does not open it"));
    let Ok(url) = Url::parse(url) else {
        return bad("it is no web address");
    };
    if !is_private(&url) {
        return bad("it is no https address");
    }
    // `https://github.com@example.org` is at example.org.
    if !url.username().is_empty() || url.password().is_some() {
        return bad("it has a name before its host");
    }
    Ok(url)
}

/// The host of an address, and its port where that is not the usual one.
pub(super) fn host(url: &str) -> Option<String> {
    let url = Url::parse(url).ok()?;
    let host = url.host_str()?;
    Some(match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    })
}

/// Letters of other scripts in a host, which can look like those of a known
/// one.
pub(super) fn looks_foreign(host: &str) -> bool {
    host.split('.')
        .any(|l| l.to_ascii_lowercase().starts_with("xn--"))
}

/// Whether both are run by the same people, as far as their names tell: the
/// same host, or one is a part of the other (`example.com`,
/// `login.example.com`).
pub(super) fn belong_together(a: &str, b: &str) -> bool {
    let (Ok(a), Ok(b)) = (Url::parse(a), Url::parse(b)) else {
        return false;
    };
    let (Some(ha), Some(hb)) = (a.domain(), b.domain()) else {
        return a.origin() == b.origin();
    };
    let is_part = |of: &str, whole: &str| {
        whole.contains('.')
            && of
                .strip_suffix(whole)
                .is_some_and(|rest| rest.ends_with('.'))
    };
    ha == hb && a.scheme() == b.scheme() || is_part(ha, hb) || is_part(hb, ha)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_https_and_this_computer() {
        for good in [
            "https://mcp.example.com/a?b=c",
            "http://localhost:3118/callback",
            "http://127.0.0.1:1/",
            "http://[::1]:8080/",
        ] {
            assert_eq!(to_open(good).expect(good).as_str(), good);
        }
        for bad in [
            "http://example.com/",
            "http://192.168.1.2/",
            "javascript:alert(1)",
            "file:///etc/passwd",
            "https://github.com@example.org/",
            "https://github.com:x@example.org/",
            "http://localhost.example.com/",
            "-https://x",
            "",
        ] {
            assert!(to_open(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn foreign_letters_are_shown_as_they_are_sent() {
        let url = to_open("https://g\u{456}thub.com/\u{202e}x y").expect("an address");
        assert!(url.as_str().is_ascii(), "{url}");
        let host = host(url.as_str()).expect("a host");
        assert!(looks_foreign(&host), "{host}");
        assert!(!looks_foreign("github.com"));
    }

    #[test]
    fn names_tell_who_belongs_together() {
        for (a, b, together) in [
            ("https://a.example.com/x", "https://a.example.com/y", true),
            ("https://example.com", "https://login.example.com", true),
            ("https://login.example.com", "https://example.com", true),
            ("https://a.example.com", "https://b.example.com", false),
            ("https://example.com", "https://notexample.com", false),
            ("https://com", "https://example.com", false),
            ("http://127.0.0.1:1", "http://localhost:1", false),
            ("http://127.0.0.1:1", "http://127.0.0.1:1", true),
            ("http://127.0.0.1:1", "http://127.0.0.1:2", false),
        ] {
            assert_eq!(belong_together(a, b), together, "{a} {b}");
        }
    }
}
