// SPDX-License-Identifier: GPL-3.0-or-later
//! The wall: a program in a sandbox reaches listed addresses only (D-168).
//!
//! The sandbox has a network of its own ([`crate::sandbox::Network::Only`]),
//! and the one way out of it is a proxy that runs here, outside. Its listener
//! is made inside and handed out before the program begins, so there is
//! nothing in there to stop or replace.
//!
//! - [`request`] reads what a program asks for, [`rules`] says whether it may,
//!   from the CLI's own list ([`lists`]) and the user's.
//! - **A name is looked up once,** after it was allowed; every address it has
//!   is judged ([`place`]), and the connection goes to one of those. So a name
//!   that leads to this computer, or to another place the next time, opens
//!   nothing.
//! - **It goes on through the user's own proxy** ([`next`]), whose password
//!   stays out here. That one looks names up itself.
//! - **Doors** are ports of this computer that the user named.
//!
//! It sees names, not what is sent: who may reach a host may send it
//! anything, and another site behind the same provider can stand behind an
//! allowed name.

mod endpoint;
pub mod lists;
pub mod next;
pub mod place;
pub mod request;
pub mod rules;

use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::{BoxFuture, select_ok};
use http::HeaderValue;
use termos_core::hosts::{Host, Target};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, copy_bidirectional};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{sleep, timeout};

pub use endpoint::{Endpoint, port};
pub use rules::{Asks, Door, Found, Mode, No, Nobody, Rules, Said, Seen};

use place::{Place, place};
use request::{Bad, Plain, Request, Through};
use rules::{Listed, judge};

/// The name of a doorway in its run's folder.
pub(crate) const DOORWAY: &str = "wall";

/// Connections at the same time; more wait. Each takes two of the files that
/// TermOS may have open, 1024 on most systems, and several tasks run at once:
/// whoever opens many in a sandbox must not bring the desktop to a stop.
pub const MOST_OPEN: usize = 64;

/// The most ports of this computer that a sandbox has.
pub const MOST_DOORS: usize = 16;

/// A program that asks sends its head at once.
const HEAD: Duration = Duration::from_secs(10);

/// For looking a name up, and for connecting. There is no other limit: an
/// answer can be silent for minutes.
const CONNECT: Duration = Duration::from_secs(30);

/// Another address of the same host is tried beside one that does not answer.
const NEXT_ADDRESS: Duration = Duration::from_millis(250);
const MOST_ADDRESSES: usize = 8;

/// How long a program may take to read an answer that ends its connection.
const LINGER: Duration = Duration::from_secs(2);

/// The variables with which programs in the sandbox find the wall.
pub fn variables(port: u16) -> Vec<(String, String)> {
    let mut all = Vec::new();
    for (name, value) in [
        ("http_proxy", format!("http://127.0.0.1:{port}")),
        ("https_proxy", format!("http://127.0.0.1:{port}")),
        ("all_proxy", format!("http://127.0.0.1:{port}")),
        // In there these are the sandbox itself, and the doors.
        ("no_proxy", "localhost,127.0.0.1,::1".to_owned()),
    ] {
        all.push((name.to_ascii_uppercase(), value.clone()));
        all.push((name.to_owned(), value));
    }
    // Node's own `fetch` knows them only with this, and Claude Code looks no
    // names up with the other.
    for name in ["NODE_USE_ENV_PROXY", "CLAUDE_CODE_PROXY_RESOLVES_HOSTS"] {
        all.push((name.to_owned(), "1".to_owned()));
    }
    all
}

/// Whether the variable `name` says something about a proxy, as many programs
/// have one of their own (`CARGO_HTTP_PROXY`, `npm_config_https_proxy`). It
/// would count more than [`variables`], and can have a password in it.
pub fn is_about_a_proxy(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.ends_with("_proxy") || name == "npm_config_noproxy"
}

/// The network of this computer. Tests have one of their own.
pub trait Outside: Send + Sync {
    fn look_up<'a>(&'a self, name: &'a str) -> BoxFuture<'a, io::Result<Vec<IpAddr>>>;
    fn connect(&self, to: SocketAddr) -> BoxFuture<'_, io::Result<TcpStream>>;
    /// Whether `ip` is one of this computer's addresses.
    fn is_mine(&self, ip: IpAddr) -> bool;
}

/// The real one.
#[derive(Debug, Clone, Copy)]
pub struct Computer;

impl Outside for Computer {
    fn look_up<'a>(&'a self, name: &'a str) -> BoxFuture<'a, io::Result<Vec<IpAddr>>> {
        Box::pin(async move {
            let found = tokio::net::lookup_host((name, 0)).await?;
            Ok(found.map(|a| a.ip()).collect())
        })
    }

    fn connect(&self, to: SocketAddr) -> BoxFuture<'_, io::Result<TcpStream>> {
        Box::pin(TcpStream::connect(to))
    }

    fn is_mine(&self, ip: IpAddr) -> bool {
        place::is_mine(ip)
    }
}

/// A wall at work. Dropped, it ends, with all its connections.
#[derive(Debug)]
pub struct Wall {
    seen: Arc<Seen>,
    task: JoinHandle<()>,
}

impl Drop for Wall {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Wall {
    /// What was refused and reached so far.
    pub fn found(&self) -> Found {
        self.seen.found()
    }
}

/// Serves the sandbox that `endpoint` belongs to, from when it starts. In a
/// tokio runtime.
pub fn serve(
    endpoint: Endpoint,
    rules: impl Into<Arc<Rules>>,
    asks: Arc<dyn Asks>,
    outside: Arc<dyn Outside>,
) -> Wall {
    start(rules, asks, outside, async move { endpoint.take().await })
}

/// Serves listeners that are there already: the proxy's, then one for each of
/// the doors.
pub fn serve_at(
    listeners: Vec<std::net::TcpListener>,
    rules: impl Into<Arc<Rules>>,
    asks: Arc<dyn Asks>,
    outside: Arc<dyn Outside>,
) -> Wall {
    start(rules, asks, outside, std::future::ready(Ok(listeners)))
}

fn start(
    rules: impl Into<Arc<Rules>>,
    asks: Arc<dyn Asks>,
    outside: Arc<dyn Outside>,
    listeners: impl Future<Output = io::Result<Vec<std::net::TcpListener>>> + Send + 'static,
) -> Wall {
    let seen = Arc::new(Seen::default());
    let cx = Arc::new(Cx {
        rules: rules.into(),
        asks,
        outside,
        seen: Arc::clone(&seen),
        room: Arc::new(Semaphore::new(MOST_OPEN)),
    });
    let task = tokio::spawn(async move {
        // Without them the sandbox does not start its program: the helper
        // waits for a word.
        let all = match listeners.await {
            Ok(all) => all,
            Err(e) => return tracing::warn!("the wall got no listeners: {e}"),
        };
        let mut each = JoinSet::new();
        for (n, l) in all.into_iter().enumerate() {
            each.spawn(accept(Arc::clone(&cx), l, n.checked_sub(1)));
        }
        while each.join_next().await.is_some() {}
    });
    Wall { seen, task }
}

struct Cx {
    rules: Arc<Rules>,
    asks: Arc<dyn Asks>,
    outside: Arc<dyn Outside>,
    seen: Arc<Seen>,
    room: Arc<Semaphore>,
}

/// `door`: which one it is, else it is the proxy.
async fn accept(cx: Arc<Cx>, listener: std::net::TcpListener, door: Option<usize>) {
    let listener = match TcpListener::from_std(listener) {
        Ok(l) => l,
        Err(e) => return tracing::warn!("the wall cannot listen: {e}"),
    };
    let mut open = JoinSet::new();
    loop {
        let stream = match listener.accept().await {
            Ok((s, _)) => s,
            Err(e) => {
                // Too many open files, most likely: it goes over.
                tracing::warn!("the wall cannot take a connection: {e}");
                sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let Ok(room) = Arc::clone(&cx.room).acquire_owned().await else {
            return;
        };
        while open.try_join_next().is_some() {}
        let cx = Arc::clone(&cx);
        open.spawn(async move {
            let _room = room;
            let _ = stream.set_nodelay(true);
            match door {
                None => cx.proxy(stream).await,
                Some(n) => cx.join(stream, n).await,
            }
        });
    }
}

/// A connection for a request.
enum Way {
    /// To the server itself.
    There(TcpStream),
    /// To the next proxy, with what signs in there.
    Through(TcpStream, Option<HeaderValue>),
}

/// Why there is none.
enum Failed {
    /// With what the program is told, where that is more than usual.
    No(No, Option<&'static str>),
    /// In words.
    Gone(String),
}

impl Cx {
    async fn join(&self, mut stream: TcpStream, door: usize) {
        let Some(door) = self.rules.doors.get(door) else {
            return;
        };
        if let Ok(mut out) = self.connect(&door.outside).await {
            let _ = copy_bidirectional(&mut stream, &mut out).await;
        }
    }

    async fn proxy(&self, mut stream: TcpStream) {
        let (request, rest) = match timeout(HEAD, read_request(&mut stream)).await {
            Ok(Ok(Some(r))) => r,
            Ok(Ok(None)) => return,
            Ok(Err(bad)) => return reply(stream, "400", &format!("TermOS: {bad}")).await,
            Err(_) => return reply(stream, "408", "TermOS: the request did not come").await,
        };
        match request {
            Request::Connect(to) => match self.tunnel(&to, &mut stream, &rest).await {
                Ok(()) => {}
                Err(why) => self.refuse(stream, &to, why).await,
            },
            // The second one could be for any host.
            Request::Plain(p) if rest.len() as u64 > p.body => {
                reply(stream, "400", "TermOS: more than one request").await;
            }
            Request::Plain(p) => match self.plain(&p, &mut stream, &rest).await {
                Ok(()) => finish(stream).await,
                Err(why) => self.refuse(stream, &p.to, why).await,
            },
        }
    }

    /// Says why, and keeps it. Where a name leads to is for the user alone.
    async fn refuse(&self, stream: TcpStream, to: &Target, why: Failed) {
        let (number, what) = match why {
            Failed::Gone(what) => ("502", what),
            Failed::No(no, what) => {
                self.seen.refused(to, no);
                let what = what.unwrap_or(match no {
                    No::Unlisted => "is not an allowed address",
                    No::Quiet => {
                        "is not an allowed address, unless the user names it in their list of hosts"
                    }
                    No::Inward(_) => "leads into the user's own network, which is not allowed",
                    No::Never(_) => "leads to a place that is never allowed",
                });
                ("403", what.to_owned())
            }
        };
        reply(stream, number, &format!("TermOS: {to} {what}")).await;
    }

    /// Whether `to` is allowed, and the connection for it.
    async fn way(&self, to: &Target, encrypted: bool) -> Result<Way, Failed> {
        if let Some(door) = self.rules.door(to) {
            let out = self.connect(&door.outside).await;
            return out.map(Way::There).map_err(Failed::Gone);
        }
        let never = |ip| Err(Failed::No(No::Never(ip), None));
        let own_ip = match &to.host {
            Host::Ip(ip) => Some(*ip),
            Host::Name(_) => None,
        };
        // By its name as well: the next proxy would take it for itself. And
        // before the lists: no entry in one would help.
        if to.host.is_loopback() || own_ip.is_some_and(|ip| place(ip) == Place::Never) {
            return never(own_ip);
        }
        let record = self.rules.mode == Mode::Record;
        let listed = self.rules.says(to);
        let is_inward = |ip: &IpAddr| matches!(self.place(*ip), Place::Private | Place::Mine);
        // A number says so itself: one question, not two.
        let inward = own_ip.filter(is_inward);
        let mut may_inward = listed == Listed::Users || record;
        match listed {
            Listed::Users | Listed::Own => {}
            _ if record => {}
            Listed::Quiet => return Err(Failed::No(No::Quiet, None)),
            Listed::Nowhere => match self.asks.ask(to, inward).await {
                Said::Yes => may_inward = inward.is_some(),
                Said::No(why) => return Err(Failed::No(No::Unlisted, why)),
            },
        }
        let hop = self.rules.next.hop(to, encrypted);
        let mut ips = match (own_ip, &to.host) {
            (Some(ip), _) => vec![ip],
            // The next proxy looks it up.
            (None, _) if hop.is_some() => Vec::new(),
            (None, host) => self.look_up(&host.to_string()).await?,
        };
        let places: Vec<(IpAddr, Place)> = ips.iter().map(|ip| (*ip, self.place(*ip))).collect();
        match judge(&places, may_inward) {
            Err(No::Inward(ip)) => {
                if let Said::No(why) = self.asks.ask(to, Some(ip)).await {
                    return Err(Failed::No(No::Inward(ip), why));
                }
                // Yes to that machine, not to others that the name leads to.
                let others = places.iter().filter(|(_, p)| *p == Place::Public);
                ips = std::iter::once(ip).chain(others.map(|(i, _)| *i)).collect();
            }
            judged => judged.map_err(|no| Failed::No(no, None))?,
        }
        if record && listed == Listed::Nowhere {
            self.seen.reached(to);
        }
        if let Some(hop) = hop {
            let ips = match &hop.at.host {
                Host::Ip(ip) => vec![*ip],
                Host::Name(n) => self.look_up(n).await?,
            };
            let out = self.connect(&at(&ips, hop.at.port)).await;
            return match out {
                Ok(out) => Ok(Way::Through(out, hop.sign_in)),
                Err(why) => Err(Failed::Gone(format!("is behind your proxy, which {why}"))),
            };
        }
        // To the very addresses that were judged.
        let out = self.connect(&at(&ips, to.port)).await;
        out.map(Way::There).map_err(Failed::Gone)
    }

    fn place(&self, ip: IpAddr) -> Place {
        match place(ip) {
            Place::Public | Place::Private if self.outside.is_mine(ip) => Place::Mine,
            p => p,
        }
    }

    async fn look_up(&self, name: &str) -> Result<Vec<IpAddr>, Failed> {
        let found = timeout(CONNECT, self.outside.look_up(name)).await;
        match found {
            Ok(Ok(ips)) if !ips.is_empty() => Ok(ips),
            _ => Err(Failed::Gone(
                "cannot be found: its name leads nowhere".into(),
            )),
        }
    }

    /// A connection to the first of `all` that answers.
    async fn connect(&self, all: &[SocketAddr]) -> Result<TcpStream, String> {
        let tries = all.iter().take(MOST_ADDRESSES).zip(0..).map(|(to, n)| {
            Box::pin(async move {
                sleep(NEXT_ADDRESS * n).await;
                self.outside.connect(*to).await
            })
        });
        let tries: Vec<_> = tries.collect();
        if tries.is_empty() {
            return Err("has no address".into());
        }
        match timeout(CONNECT, select_ok(tries)).await {
            Ok(Ok((out, _))) => {
                let _ = out.set_nodelay(true);
                Ok(out)
            }
            Ok(Err(e)) => Err(format!("cannot be reached ({})", e.kind())),
            Err(_) => Err("does not answer".into()),
        }
    }

    /// `CONNECT`: joins the two, and looks at nothing of what they say.
    async fn tunnel(
        &self,
        to: &Target,
        stream: &mut TcpStream,
        early: &[u8],
    ) -> Result<(), Failed> {
        let (mut out, first) = match self.way(to, true).await? {
            Way::There(out) => (out, Vec::new()),
            Way::Through(mut out, sign_in) => {
                let sign_in = sign_in.as_ref();
                let ask = request::connect(to, Through { sign_in });
                let first = timeout(CONNECT, let_through(&mut out, &ask)).await;
                let first = first.unwrap_or_else(|_| Err("your proxy does not answer".into()));
                let why = |w| Failed::Gone(format!("cannot be reached: {w}"));
                (out, first.map_err(why)?)
            }
        };
        let joined = async {
            let yes = b"HTTP/1.1 200 Connection established\r\n\r\n";
            stream.write_all(yes).await?;
            stream.write_all(&first).await?;
            out.write_all(early).await?;
            copy_bidirectional(stream, &mut out).await
        };
        // However it ends, one of them ended it.
        let _ = joined.await;
        Ok(())
    }

    /// One request without encryption, and its answer.
    async fn plain(&self, p: &Plain, stream: &mut TcpStream, early: &[u8]) -> Result<(), Failed> {
        let (mut out, head) = match self.way(&p.to, false).await? {
            Way::There(out) => (out, p.head(None)),
            Way::Through(out, sign_in) => {
                let sign_in = sign_in.as_ref();
                (out, p.head(Some(Through { sign_in })))
            }
        };
        let (mut from, mut back) = stream.split();
        let (mut answer, mut there) = out.split();
        let gone = |_| Failed::Gone("ended the connection".into());
        there.write_all(&head).await.map_err(gone)?;
        let up = async {
            let mut left = p.body;
            let mut open = true;
            let mut buf = vec![0; 16 * 1024];
            let mut part = early;
            loop {
                let n = part.len() as u64;
                if n > left {
                    // Another request, which could be for any host.
                    return;
                }
                left -= n;
                // It can have answered already, and read no further.
                open = open && there.write_all(part).await.is_ok();
                match from.read(&mut buf).await {
                    Ok(0) => {
                        let _ = there.shutdown().await;
                        return std::future::pending().await;
                    }
                    Ok(n) => part = &buf[..n],
                    Err(_) => return,
                }
            }
        };
        let down = tokio::io::copy(&mut answer, &mut back);
        tokio::select! {
            () = up => {}
            _ = down => {}
        }
        Ok(())
    }
}

fn at(ips: &[IpAddr], port: u16) -> Vec<SocketAddr> {
    ips.iter().map(|ip| SocketAddr::new(*ip, port)).collect()
}

/// The request, and what came after its head; `None` when the program went
/// away.
async fn read_request(stream: &mut TcpStream) -> Result<Option<(Request, Vec<u8>)>, Bad> {
    let mut buf = Vec::new();
    loop {
        if let Some((request, len)) = request::parse(&buf)? {
            return Ok(Some((request, buf.split_off(len))));
        }
        if !matches!(stream.read_buf(&mut buf).await, Ok(1..)) {
            return Ok(None);
        }
    }
}

/// Asks the next proxy with `ask`; returns what came after its yes.
async fn let_through(out: &mut TcpStream, ask: &[u8]) -> Result<Vec<u8>, String> {
    let gone = |_| "your proxy ended the connection".to_owned();
    out.write_all(ask).await.map_err(gone)?;
    let mut buf = Vec::new();
    loop {
        if let Some((number, len)) = request::answer(&buf).map_err(|e| e.to_string())? {
            return match number {
                200..=299 => Ok(buf.split_off(len)),
                n => Err(format!("your proxy answered {n}")),
            };
        }
        if out.read_buf(&mut buf).await.map_err(gone)? == 0 {
            return Err("your proxy ended the connection".into());
        }
    }
}

/// An answer of the wall's own, the last one on its connection. In the first
/// line as well: some programs show nothing else.
async fn reply(mut stream: TcpStream, number: &str, text: &str) {
    let len = text.len() + 1;
    let answer = format!(
        "HTTP/1.1 {number} {text}\r\nContent-Type: text/plain; charset=utf-8\r\n\
         Content-Length: {len}\r\nConnection: close\r\n\r\n{text}\n"
    );
    if stream.write_all(answer.as_bytes()).await.is_ok() {
        finish(stream).await;
    }
}

/// Ends the connection so that the other side can read what it was sent: with
/// something unread, the system would throw that away.
async fn finish(mut stream: TcpStream) {
    if stream.shutdown().await.is_err() {
        return;
    }
    let _ = timeout(LINGER, async {
        let mut buf = vec![0; 16 * 1024];
        while matches!(stream.read(&mut buf).await, Ok(1..)) {}
    })
    .await;
}
