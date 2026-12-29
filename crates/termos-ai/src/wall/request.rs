// SPDX-License-Identifier: GPL-3.0-or-later
//! What a program asks the wall for: the head of one HTTP request to a proxy.
//!
//! Made by hand and strict, since what this file reads and what the next
//! server reads must be the same request. Whatever can be read in two ways is
//! refused, and of a plain request only the parts are taken over: its head is
//! written anew ([`Plain::head`]).

use http::HeaderValue;
use termos_core::hosts::Target;

/// The longest head, and the most lines in it.
pub const LONGEST: usize = 16 * 1024;
pub const MOST_LINES: usize = 100;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    /// `CONNECT host:port`: whatever comes after it is for that server.
    Connect(Target),
    /// `GET http://host/path`, without encryption.
    Plain(Plain),
}

/// A request without encryption, and how long its body is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plain {
    pub to: Target,
    pub body: u64,
    method: String,
    path: String,
    version: &'static str,
    /// The fields that go on, each with its line's end.
    fields: Vec<u8>,
    /// Whether it said how long its body is.
    counted: bool,
}

/// Why something is no request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct Bad(pub &'static str);

/// The request at the beginning of `bytes`, and how many of them its head has;
/// `None` while the head is not whole.
pub fn parse(bytes: &[u8]) -> Result<Option<(Request, usize)>, Bad> {
    let Some(len) = head_len(bytes)? else {
        return Ok(None);
    };
    // Without the empty line.
    let mut lines = bytes[..len - 4]
        .split(|b| *b == b'\n')
        .map(|l| l.strip_suffix(b"\r").unwrap_or(l));
    let first = lines.next().unwrap_or_default();
    let (method, target, version) = request_line(first)?;

    let fields = lines.map(field).collect::<Result<Vec<_>, _>>()?;
    let of = |name: &'static str| {
        let all = fields.iter().filter(move |f| f.name == name);
        all.map(|f| f.value)
    };
    if of("transfer-encoding").next().is_some() {
        return Err(Bad("a body in pieces (Transfer-Encoding) is not passed on"));
    }
    let mut lengths = of("content-length");
    let body = lengths.next().map(length).transpose()?;
    if lengths.next().is_some() {
        return Err(Bad("it has two lengths"));
    }

    if method == "CONNECT" {
        let to = Target::of_authority(target, None);
        let to = to.map_err(|_| Bad("that is not HOST:PORT"))?;
        return Ok(Some((Request::Connect(to), len)));
    }
    let (to, path) = whole(target)?;
    // For this connection alone; and what `Connection` names, too.
    let named: Vec<String> = of("connection")
        .flat_map(|v| v.split(|b| *b == b','))
        .map(|w| String::from_utf8_lossy(w.trim_ascii()).to_ascii_lowercase())
        .collect();
    let stays = |name: &str| {
        name.starts_with("proxy-")
            || SINGLE.contains(&name)
            || OURS.contains(&name)
            || named.iter().any(|n| n == name)
    };
    let mut kept = Vec::new();
    for f in fields.iter().filter(|f| !stays(&f.name)) {
        kept.extend_from_slice(f.line);
        kept.extend_from_slice(b"\r\n");
    }
    let plain = Plain {
        to,
        body: body.unwrap_or(0),
        method: method.to_owned(),
        path,
        version,
        fields: kept,
        counted: body.is_some(),
    };
    Ok(Some((Request::Plain(plain), len)))
}

/// Fields for one connection alone.
const SINGLE: &[&str] = &[
    "connection",
    "keep-alive",
    "te",
    "trailer",
    "upgrade",
    "http2-settings",
];

/// Written anew from what was understood.
const OURS: &[&str] = &["host", "content-length"];

/// Where the head ends, by its bytes alone. In the order of the bytes, so that
/// a head in pieces comes to the same.
fn head_len(bytes: &[u8]) -> Result<Option<usize>, Bad> {
    let (mut start, mut lines) = (0, 0);
    let mut before = 0;
    for (i, b) in bytes.iter().copied().enumerate().take(LONGEST) {
        match b {
            b'\n' if before != b'\r' => return Err(Bad("a line ends without CR")),
            b'\n' => {
                if i - start == 1 {
                    return match lines {
                        0 => Err(Bad("it begins with an empty line")),
                        _ => Ok(Some(i + 1)),
                    };
                }
                (start, lines) = (i + 1, lines + 1);
                if lines > MOST_LINES {
                    return Err(Bad("it has too many lines"));
                }
            }
            _ if before == b'\r' => return Err(Bad("a CR in a line")),
            b'\r' | b'\t' => {}
            _ if b.is_ascii_control() => return Err(Bad("a control character")),
            _ => {}
        }
        before = b;
    }
    if bytes.len() >= LONGEST {
        return Err(Bad("its head is too long"));
    }
    Ok(None)
}

fn request_line(line: &[u8]) -> Result<(&str, &str, &'static str), Bad> {
    const BAD: Bad = Bad("that is not an HTTP request");
    let line = std::str::from_utf8(line).map_err(|_| BAD)?;
    let words: Vec<&str> = line.split(' ').collect();
    let [method, target, version] = words[..] else {
        return Err(BAD);
    };
    let version = match version {
        "HTTP/1.1" => "HTTP/1.1",
        "HTTP/1.0" => "HTTP/1.0",
        _ => return Err(BAD),
    };
    let word = method.bytes().all(is_token) && target.bytes().all(|b| b.is_ascii_graphic());
    if method.is_empty() || target.is_empty() || !word {
        return Err(BAD);
    }
    Ok((method, target, version))
}

/// `http://host/path` as the server and the path.
fn whole(target: &str) -> Result<(Target, String), Bad> {
    let scheme = target.get(..7).unwrap_or_default();
    if !scheme.eq_ignore_ascii_case("http://") {
        return Err(Bad("a proxy is asked for http://… or with CONNECT"));
    }
    let rest = &target[7..];
    if rest.contains('#') {
        return Err(Bad("an address with # in it"));
    }
    let end = rest.find(['/', '?']).unwrap_or(rest.len());
    let to = Target::of_authority(&rest[..end], Some(80));
    let to = to.map_err(|_| Bad("that is not the address of a host"))?;
    let path = &rest[end..];
    let slash = if path.starts_with('/') { "" } else { "/" };
    Ok((to, format!("{slash}{path}")))
}

struct Field<'a> {
    /// In small letters.
    name: String,
    value: &'a [u8],
    line: &'a [u8],
}

fn field(line: &[u8]) -> Result<Field<'_>, Bad> {
    // A space before the colon, or a line that goes on with the one before it,
    // is no name.
    let colon = line.iter().position(|b| *b == b':');
    let colon = colon.ok_or(Bad("a line without a colon"))?;
    let (name, value) = (&line[..colon], &line[colon + 1..]);
    if name.is_empty() || !name.iter().copied().all(is_token) {
        return Err(Bad("a field without a proper name"));
    }
    Ok(Field {
        name: String::from_utf8_lossy(name).to_ascii_lowercase(),
        value: value.trim_ascii(),
        line,
    })
}

fn length(value: &[u8]) -> Result<u64, Bad> {
    const BAD: Bad = Bad("its length is no number");
    // `parse` alone would also take `+5`.
    if !value.iter().all(u8::is_ascii_digit) {
        return Err(BAD);
    }
    let text = std::str::from_utf8(value).map_err(|_| BAD)?;
    text.parse().map_err(|_| BAD)
}

/// RFC 9110's `tchar`.
fn is_token(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b)
}

/// How a request goes on through the user's own proxy.
#[derive(Debug, Clone, Copy)]
pub struct Through<'a> {
    pub sign_in: Option<&'a HeaderValue>,
}

impl Plain {
    /// The head for the server itself, or for the next proxy. The connection
    /// ends with the answer: a second request on it could be for any host.
    pub fn head(&self, through: Option<Through<'_>>) -> Vec<u8> {
        let host = match self.to.port {
            80 => self.to.host.to_string(),
            port => format!("{}:{port}", self.to.host),
        };
        let whole = through.map(|_| format!("http://{host}"));
        let mut out = format!(
            "{} {}{} {}\r\nHost: {host}\r\n",
            self.method,
            whole.unwrap_or_default(),
            self.path,
            self.version
        )
        .into_bytes();
        out.extend_from_slice(&self.fields);
        if self.counted {
            out.extend_from_slice(format!("Content-Length: {}\r\n", self.body).as_bytes());
        }
        out.extend_from_slice(b"Connection: close\r\n");
        sign_in(&mut out, through);
        out.extend_from_slice(b"\r\n");
        out
    }
}

/// `CONNECT` for the next proxy.
pub fn connect(to: &Target, through: Through<'_>) -> Vec<u8> {
    let at = format!("{}:{}", to.host, to.port);
    let mut out = format!("CONNECT {at} HTTP/1.1\r\nHost: {at}\r\n").into_bytes();
    sign_in(&mut out, Some(through));
    out.extend_from_slice(b"\r\n");
    out
}

fn sign_in(out: &mut Vec<u8>, through: Option<Through<'_>>) {
    if let Some(value) = through.and_then(|t| t.sign_in) {
        out.extend_from_slice(b"Proxy-Authorization: ");
        out.extend_from_slice(value.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
}

/// What the next proxy answers to `CONNECT`: its number and how long the
/// answer is; `None` while it is not whole.
pub fn answer(bytes: &[u8]) -> Result<Option<(u16, usize)>, Bad> {
    const BAD: Bad = Bad("the next proxy gave no HTTP answer");
    let end = bytes.windows(4).position(|w| w == b"\r\n\r\n");
    let Some(end) = end else {
        return if bytes.len() < LONGEST {
            Ok(None)
        } else {
            Err(BAD)
        };
    };
    let rest = bytes.strip_prefix(b"HTTP/1.").ok_or(BAD)?;
    let number = match rest {
        [b'0' | b'1', b' ', number @ ..] => number.get(..3).ok_or(BAD)?,
        _ => return Err(BAD),
    };
    let number = std::str::from_utf8(number).map_err(|_| BAD)?;
    Ok(Some((number.parse().map_err(|_| BAD)?, end + 4)))
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn whole_head(text: &str) -> Result<Request, Bad> {
        let got = parse(text.as_bytes())?.expect("the head is whole");
        assert_eq!(got.1, text.find("\r\n\r\n").expect("an end") + 4);
        Ok(got.0)
    }

    fn plain(text: &str) -> Plain {
        match whole_head(text) {
            Ok(Request::Plain(p)) => p,
            other => panic!("{text:?}: {other:?}"),
        }
    }

    fn text(bytes: &[u8]) -> String {
        String::from_utf8_lossy(bytes).into_owned()
    }

    #[test]
    fn requests_are_read() {
        let to = Target::parse("a.example", 8443).expect("a host");
        assert_eq!(
            whole_head("CONNECT A.example:8443 HTTP/1.1\r\nHost: evil.example\r\n\r\n"),
            Ok(Request::Connect(to))
        );
        // What comes after the head stays where it is.
        let early = b"CONNECT a.example:443 HTTP/1.1\r\n\r\n\x16\x03\n\n";
        let (_, len) = parse(early).expect("good").expect("whole");
        assert_eq!(&early[len..], b"\x16\x03\n\n");

        let p = plain(
            "POST http://a.example:81/x?y=http://z HTTP/1.1\r\nHost: evil.example\r\nX-One: 1\r\n\
             content-length: 5\r\nProxy-Authorization: Basic eDp5\r\nProxy-Connection: keep-alive\r\n\
             Connection: X-Two, content-length\r\nConnection: x-three\r\nx-two: 2\r\nX-Three: 3\r\n\
             Upgrade: h2c\r\nAccept: \u{e9}\r\nHOST: other.example\r\n\r\n",
        );
        assert_eq!(p.body, 5);
        assert_eq!(p.to.to_string(), "a.example:81");
        assert_eq!(
            text(&p.head(None)),
            "POST /x?y=http://z HTTP/1.1\r\nHost: a.example:81\r\nX-One: 1\r\nAccept: \u{e9}\r\n\
             Content-Length: 5\r\nConnection: close\r\n\r\n"
        );
        let sign_in = HeaderValue::from_static("Basic eDp5");
        let through = Through {
            sign_in: Some(&sign_in),
        };
        let head = text(&p.head(Some(through)));
        assert!(head.starts_with("POST http://a.example:81/x?y=http://z HTTP/1.1\r\nHost: a"));
        assert!(head.ends_with("Connection: close\r\nProxy-Authorization: Basic eDp5\r\n\r\n"));
        assert_eq!(
            text(&connect(&p.to, through)),
            "CONNECT a.example:81 HTTP/1.1\r\nHost: a.example:81\r\nProxy-Authorization: Basic eDp5\r\n\r\n"
        );

        for (address, first) in [
            ("http://a.example", "GET / HTTP/1.0\r\nHost: a.example\r\n"),
            (
                "HTTP://A.example?q",
                "GET /?q HTTP/1.0\r\nHost: a.example\r\n",
            ),
            // Its port has to be named, though it is one of the web's.
            (
                "http://a.example:443/",
                "GET / HTTP/1.0\r\nHost: a.example:443\r\n",
            ),
            ("http://[::1]:80/", "GET / HTTP/1.0\r\nHost: [::1]\r\n"),
        ] {
            let p = plain(&format!("GET {address} HTTP/1.0\r\n\r\n"));
            assert!(text(&p.head(None)).starts_with(first), "{address}");
        }
    }

    /// Where two servers could see two requests in one, or another host.
    #[test]
    fn requests_that_can_be_read_two_ways_are_refused() {
        let get = "GET http://a.example/ HTTP/1.1\r\n";
        let post = "POST http://a.example/ HTTP/1.1\r\n";
        for bad in [
            format!("{get}A: b\nC: d\r\n\r\n"),
            format!("{get}A: b\rC: d\r\n\r\n"),
            "GET http://a.example/ HTTP/1.1\n\n".into(),
            format!("{get}A: b\r\n folded\r\n\r\n"),
            format!("{get}A: b\r\n\tfolded\r\n\r\n"),
            format!("{get} A: b\r\n\r\n"),
            format!("{post}Content-Length : 5\r\n\r\n"),
            format!("{post}Content-Length\t: 5\r\n\r\n"),
            format!("{post}Transfer-Encoding: chunked\r\n\r\n"),
            format!("{post}transfer-encoding: identity\r\nContent-Length: 5\r\n\r\n"),
            format!("{post}Content-Length: 5\r\nContent-Length: 5\r\n\r\n"),
            format!("{post}Content-Length: 5, 5\r\n\r\n"),
            format!("{post}Content-Length: +5\r\n\r\n"),
            format!("{post}Content-Length: -5\r\n\r\n"),
            format!("{post}Content-Length: 0x5\r\n\r\n"),
            format!("{post}Content-Length:\r\n\r\n"),
            format!("{post}Content-Length: 99999999999999999999\r\n\r\n"),
            format!("{get}: b\r\n\r\n"),
            format!("{get}no colon\r\n\r\n"),
            format!("{get}A: b\0c\r\n\r\n"),
            format!("\r\n{get}\r\n"),
            "GET  http://a.example/ HTTP/1.1\r\n\r\n".into(),
            "GET http://a.example/ x HTTP/1.1\r\n\r\n".into(),
            "GET\thttp://a.example/ HTTP/1.1\r\n\r\n".into(),
            "GET http://a.example/ HTTP/1.2\r\n\r\n".into(),
            "GET http://a.example/ HTTP/2.0\r\n\r\n".into(),
            "GET http://a.example/\r\n\r\n".into(),
            "GET / HTTP/1.1\r\nHost: a.example\r\n\r\n".into(),
            "GET https://a.example/ HTTP/1.1\r\n\r\n".into(),
            "GET ftp://a.example/ HTTP/1.1\r\n\r\n".into(),
            "GET http://me@a.example/ HTTP/1.1\r\n\r\n".into(),
            "GET http://a.example\\@b.example/ HTTP/1.1\r\n\r\n".into(),
            "GET http://a.example#@b.example/ HTTP/1.1\r\n\r\n".into(),
            "GET http:///x HTTP/1.1\r\n\r\n".into(),
            "GET http://127.1/ HTTP/1.1\r\n\r\n".into(),
            "GET http://b\u{fc}cher.example/ HTTP/1.1\r\n\r\n".into(),
            "CONNECT a.example HTTP/1.1\r\n\r\n".into(),
            "CONNECT me@a.example:443 HTTP/1.1\r\n\r\n".into(),
            "CONNECT http://a.example:443 HTTP/1.1\r\n\r\n".into(),
            "CONNECT a.example:443/ HTTP/1.1\r\n\r\n".into(),
            "connect a.example:443 HTTP/1.1\r\n\r\n".into(),
        ] {
            assert!(parse(bad.as_bytes()).is_err(), "{bad:?}");
        }
        let long = format!("{get}A: {}\r\n\r\n", "x".repeat(LONGEST));
        assert!(parse(long.as_bytes()).is_err());
        assert!(
            parse(&long.as_bytes()[..LONGEST - 1])
                .expect("not yet")
                .is_none()
        );
        let many = format!("{get}{}\r\n", "A: b\r\n".repeat(MOST_LINES));
        assert!(parse(many.as_bytes()).is_err());
        let few = format!("{get}{}\r\n", "A: b\r\n".repeat(MOST_LINES - 1));
        assert!(parse(few.as_bytes()).is_ok());
    }

    #[test]
    fn the_next_proxys_answer() {
        assert_eq!(answer(b"HTTP/1.1 200 OK\r\nA: b\r\n"), Ok(None));
        let whole = b"HTTP/1.0 200\r\n\r\nhello";
        assert_eq!(answer(whole), Ok(Some((200, whole.len() - 5))));
        assert_eq!(answer(b"HTTP/1.1 407 No\r\n\r\n"), Ok(Some((407, 19))));
        for bad in [
            "SSH-2.0\r\n\r\n",
            "HTTP/2 200\r\n\r\n",
            "HTTP/1.1 x\r\n\r\n",
        ] {
            assert!(answer(bad.as_bytes()).is_err(), "{bad:?}");
        }
        assert!(answer(&[b'x'; LONGEST]).is_err());
    }

    proptest! {
        /// It never matters how the bytes come.
        #[test]
        fn a_head_in_pieces_is_the_same(
            head in "(GET|POST|CONNECT) (http://a.b/|a.b:1)( HTTP/1.1)?(\r\n|\n)([A-Ca-c: \r\n\t0-9]{0,30})\r\n\r\n",
            more in "[a-z\r\n]{0,8}",
        ) {
            let all = format!("{head}{more}").into_bytes();
            let end = parse(&all);
            for n in 0..all.len() {
                match parse(&all[..n]) {
                    Ok(None) => {}
                    early => prop_assert_eq!(&early, &end),
                }
            }
        }

        /// What goes on is one request, to that host.
        #[test]
        fn what_goes_on_reads_the_same(fields in "([A-Za-z-]{1,17}: ?[ -~]{0,9}\r\n){0,5}") {
            let text = format!("POST http://a.example:81/x HTTP/1.1\r\n{fields}\r\n");
            if let Ok(Some((Request::Plain(p), _))) = parse(text.as_bytes()) {
                let next = p.head(Some(Through { sign_in: None }));
                let (again, len) = parse(&next).expect("good").expect("whole");
                prop_assert_eq!(len, next.len());
                let Request::Plain(again) = again else { panic!("{again:?}") };
                prop_assert_eq!((&again.to, again.body), (&p.to, p.body));
                prop_assert_eq!(&again.fields, &p.fields);
            }
        }
    }
}
