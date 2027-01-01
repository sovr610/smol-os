// SPDX-License-Identifier: GPL-3.0-or-later
//! One page that is open (D-184): the session's screen goes there, and what
//! the device may do comes back.

use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures_util::{SinkExt as _, StreamExt as _};
use http::header::{self, HeaderValue};
use http::{Request, Response, StatusCode};
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::upgrade::Upgraded;
use hyper_util::rt::TokioIo;
use serde_json::json;
use termos_core::agents::{Calm, Row};
use termos_core::app::AppWaker;
use termos_core::proto::{ClientMsg, PROTOCOL_VERSION, ServerMsg, WEB_TERM};
use termos_render::caps::{Caps, Graphics, PxSize};
use termos_render::color::ColorDepth;
use tokio::sync::Notify;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::{Role, WebSocketConfig};

use crate::auth::Rights;
use crate::gate::{Inner, Place, Who, lock};
use crate::wire::{self, Frames, FromPage};
use crate::{Screen, ToServer};

/// How long a page may take for its first words, and for each message.
const PATIENCE: Duration = Duration::from_secs(20);
/// A phone that went out of reach says nothing: it is asked now and then.
const ASK_EVERY: Duration = Duration::from_secs(45);

/// So many messages of a device that types are passed on before it is asked
/// whether the server keeps up.
const AT_ONCE: u32 = 64;
const OFF: &str = "remote access was switched off";
const LINK_OVER: &str = "this link is no longer good";

type Socket = WebSocketStream<TokioIo<Upgraded>>;

/// The page's text in the address after `name=`.
fn query(req: &Request<Incoming>, name: &str) -> Option<String> {
    let all = req.uri().query()?;
    let found = all
        .split('&')
        .find_map(|p| p.strip_prefix(name)?.strip_prefix('='))?;
    // Names of sessions are letters, digits, `-`, `_` and `.`; the page
    // writes anything else as `%xx`.
    let mut out = Vec::with_capacity(found.len());
    let mut bytes = found.bytes();
    while let Some(b) = bytes.next() {
        out.push(if b == b'%' {
            let hex = [bytes.next()?, bytes.next()?];
            u8::from_str_radix(std::str::from_utf8(&hex).ok()?, 16).ok()?
        } else {
            b
        });
    }
    String::from_utf8(out).ok().filter(|s| !s.is_empty())
}

/// Makes a live connection of a request.
pub(crate) fn upgrade(
    inner: &Arc<Inner>,
    mut req: Request<Incoming>,
    place: Arc<Place>,
) -> Response<Full<Bytes>> {
    let refuse = |status| {
        let mut r = Response::new(Full::new(Bytes::new()));
        *r.status_mut() = status;
        r
    };
    let wants = req
        .headers()
        .get(header::UPGRADE)
        .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"websocket"));
    let Some(key) = req
        .headers()
        .get(header::SEC_WEBSOCKET_KEY)
        .filter(|_| wants)
    else {
        return refuse(StatusCode::UPGRADE_REQUIRED);
    };
    let accept = derive_accept_key(key.as_bytes());
    let Ok(accept) = HeaderValue::from_str(&accept) else {
        return refuse(StatusCode::BAD_REQUEST);
    };
    let cookie = inner.cookie_of(req.headers());
    // Only who may type has much to say.
    let may_paste = cookie.as_deref().is_some_and(|c| {
        let doors = lock(&inner.doors);
        doors.has_cookie(c).is_some_and(|d| d.rights == Rights::All)
    });
    let longest = if may_paste {
        wire::LONGEST
    } else {
        wire::LONGEST_OTHERS
    };
    let session = query(&req, "session");
    let inner = Arc::clone(inner);
    let upgraded = hyper::upgrade::on(&mut req);
    tokio::spawn(async move {
        let Ok(up) = upgraded.await else { return };
        let limits = WebSocketConfig::default()
            .max_message_size(Some(longest))
            .max_frame_size(Some(longest));
        let io = TokioIo::new(up);
        let mut ws = WebSocketStream::from_raw_socket(io, Role::Server, Some(limits)).await;
        let why = open(&inner, &mut ws, cookie, session).await;
        let bye = json!({ "t": "bye", "why": why }).to_string();
        let end = async {
            let _ = ws.send(Message::text(bye)).await;
            let _ = ws.close(None).await;
            // What the page still says is read until it hangs up too. To close
            // with something unread breaks the connection, and the page may
            // never hear why.
            while let Some(Ok(_)) = ws.next().await {}
        };
        let _ = tokio::time::timeout(Duration::from_secs(2), end).await;
        drop(place);
    });
    let mut r = refuse(StatusCode::SWITCHING_PROTOCOLS);
    let h = r.headers_mut();
    h.insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
    h.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
    h.insert(header::SEC_WEBSOCKET_ACCEPT, accept);
    r
}

/// The page's next words; `None`: it has gone, or talks nonsense.
async fn next(ws: &mut Socket) -> Option<FromPage> {
    loop {
        match ws.next().await?.ok()? {
            Message::Text(t) => return wire::from_page(t.as_str()),
            Message::Ping(_) | Message::Pong(_) => {}
            _ => return None,
        }
    }
}

async fn send(ws: &mut Socket, msg: Message) -> Result<(), &'static str> {
    match tokio::time::timeout(PATIENCE, ws.send(msg)).await {
        Ok(Ok(())) => Ok(()),
        _ => Err("the connection is gone"),
    }
}

/// Counts an open page for as long as it is.
struct Counted<'a>(&'a Inner, Who);

impl<'a> Counted<'a> {
    fn new(inner: &'a Inner, who: Who) -> Self {
        inner.count(who, true);
        Self(inner, who)
    }
}

impl Drop for Counted<'_> {
    fn drop(&mut self) {
        self.0.count(self.1, false);
    }
}

/// Until when, and how, this page may go on; `None`: not any more.
fn may(inner: &Inner, who: Who) -> Option<(Rights, Option<Instant>)> {
    let doors = lock(&inner.doors);
    match who {
        Who::Device(id) => {
            let d = doors.by_id(id)?;
            let left = d.until.saturating_sub(crate::auth::unix_now());
            Some((
                d.rights,
                Instant::now().checked_add(Duration::from_secs(left)),
            ))
        }
        Who::Link(id) => Some((Rights::Look, Some(doors.link_by_id(id)?.until))),
    }
}

fn caps(cell: (u16, u16), bg: u32, calm: bool) -> Caps {
    let px = |n: u16| u32::from(n.clamp(4, 64));
    Caps {
        color: ColorDepth::Truecolor,
        graphics: Graphics {
            kitty: true,
            ..Graphics::default()
        },
        cell_px: Some(PxSize {
            width: px(cell.0),
            height: px(cell.1),
        }),
        background: Some(wire::color(bg)),
        term: WEB_TERM.into(),
        terminal: Some("TermOS's page".into()),
        // As over SSH: no animations, and links open there.
        remote: true,
        reduced_motion: calm,
        ..Caps::default()
    }
}

/// Serves a page until one side ends it; why, for the page.
async fn open(
    inner: &Arc<Inner>,
    ws: &mut Socket,
    cookie: Option<String>,
    session: Option<String>,
) -> String {
    let first = tokio::time::timeout(PATIENCE, next(ws)).await;
    let mut first = first.ok().flatten();
    // A link counts also where a device is signed in: who opens one wants to
    // see what others see.
    let (who, rights, session) = match first {
        Some(FromPage::Link { ref token }) => {
            let link = lock(&inner.doors).link(token).cloned();
            let Some(link) = link else {
                return LINK_OVER.into();
            };
            first = tokio::time::timeout(PATIENCE, next(ws))
                .await
                .ok()
                .flatten();
            let session = link.id_there.unwrap_or(link.session);
            (Who::Link(link.id), Rights::Look, Some(session))
        }
        Some(FromPage::Hello { ref key, .. }) => {
            let doors = lock(&inner.doors);
            let of = |c: &String| doors.device(c, key.as_deref()?);
            match cookie.as_ref().and_then(of) {
                Some(d) => (Who::Device(d.id), d.rights, session),
                None => return "sign-in".into(),
            }
        }
        _ => return "sign-in".into(),
    };
    let Some(FromPage::Hello {
        cols,
        rows,
        cell,
        bg,
        calm,
        ..
    }) = first
    else {
        return "the page said nothing".into();
    };
    let Some(desk) = inner.desk() else {
        return "TermOS is not ready".into();
    };
    let mut screen = match desk.attach(session, rights != Rights::All).await {
        Ok(s) => s,
        Err(e) => return e,
    };
    let (cols, rows) = wire::size(cols, rows);
    (screen.tell)(ToServer::Msg(ClientMsg::Hello {
        version: PROTOCOL_VERSION,
        caps: caps(cell, bg, calm),
        cols,
        rows,
    }));
    let _counted = Counted::new(inner, who);
    let hello = json!({ "t": "hello", "session": screen.session, "rights": rights });
    if let Err(e) = send(ws, Message::text(hello.to_string())).await {
        return e.into();
    }
    match live(inner, ws, &mut screen, who, rights).await {
        Ok(why) => why,
        Err(e) => e.into(),
    }
}

/// Which agents are on the page, each with its question, and since when that is
/// so. A list that has just moved can have put another question under a finger
/// that was on its way, and so can an answer, which takes its question away.
struct Asked {
    rows: Vec<(u64, Option<u64>)>,
    calm: Calm,
}

const LATE: &str = "that is no longer open";

impl Asked {
    fn new() -> Self {
        Self {
            rows: Vec::new(),
            calm: Calm::starts(Instant::now()),
        }
    }

    fn shown(&mut self, rows: &[Row]) {
        let of = |r: &Row| (r.key.get(), r.question.as_ref().map(|q| q.id().get()));
        let now: Vec<_> = rows.iter().map(of).collect();
        if now != self.rows {
            self.rows = now;
            self.calm = Calm::starts(Instant::now());
        }
    }

    /// Whether the user's answer to `q`, which has just come, can be meant for
    /// it. After it, none is for a moment.
    fn takes(&mut self, q: u64) -> Result<(), &'static str> {
        if !self.rows.iter().any(|(_, x)| *x == Some(q)) {
            return Err(LATE);
        }
        let now = Instant::now();
        let calm = self.calm.is_calm(now);
        self.calm = Calm::starts(now);
        calm.then_some(())
            .ok_or("that came too soon after something else: look again")
    }
}

async fn live(
    inner: &Arc<Inner>,
    ws: &mut Socket,
    screen: &mut Screen,
    who: Who,
    rights: Rights,
) -> Result<String, &'static str> {
    let mut frames = Frames::default();
    let mut asked = Asked::new();
    let mut changed = inner.changed.subscribe();
    let mut opened = inner.opened.subscribe();
    // A frame is on its way: one word that it is shown counts.
    let mut drawing = false;
    let mut typed = 0;
    let reader = inner.agents.reader();
    let news = Arc::new(Notify::new());
    if rights.sees_agents() {
        let n = Arc::clone(&news);
        reader.on_change(AppWaker::new(move || n.notify_one()));
        news.notify_one();
    }
    let mut ask_at = tokio::time::Instant::now() + ASK_EVERY;
    let mut heard = true;
    loop {
        if !lock(&inner.config).enabled {
            return Ok(OFF.into());
        }
        // Looked at again after every change, and when its time is over.
        let Some((now, until)) = may(inner, who) else {
            return Ok(match who {
                Who::Device(_) => "signed out".into(),
                Who::Link(_) => LINK_OVER.into(),
            });
        };
        if now != rights {
            return Ok("again".into());
        }
        let over = tokio::time::Instant::from_std(until.unwrap_or_else(Instant::now));
        tokio::select! {
            msg = ws.next() => {
                heard = true;
                let text = match msg {
                    Some(Ok(Message::Text(t))) => t,
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                    _ => return Err("the connection is gone"),
                };
                let msg = wire::from_page(text.as_str()).ok_or("the page talks nonsense")?;
                match &msg {
                    FromPage::Shown => {
                        if std::mem::take(&mut drawing) {
                            (screen.tell)(ToServer::Shown);
                        }
                    }
                    FromPage::Answer { q, a } if rights.sees_agents() => {
                        let done = answer(inner, &mut asked, *q, a);
                        let v = json!({ "t": "answered", "q": q, "error": done.err() });
                        send(ws, Message::text(v.to_string())).await?;
                    }
                    _ if rights == Rights::All => {
                        if let Some(m) = wire::input(&msg) {
                            (screen.tell)(ToServer::Msg(m));
                            typed += 1;
                        }
                        // Not faster than the server works it off.
                        if typed >= AT_ONCE && let Some(desk) = inner.desk() {
                            typed = 0;
                            desk.sessions().await;
                        }
                    }
                    _ => {}
                }
            }
            msg = screen.rx.recv() => {
                let out = match msg {
                    Some(ServerMsg::Frame(f)) => {
                        drawing = true;
                        Message::text(frames.frame(&f))
                    }
                    Some(ServerMsg::ImageData { id, chunk, last }) => {
                        Message::binary(wire::picture(id, last, &chunk))
                    }
                    Some(ServerMsg::ImageFree { id }) => {
                        Message::text(json!({ "t": "free", "id": id }).to_string())
                    }
                    Some(ServerMsg::Clipboard(text)) => {
                        Message::text(json!({ "t": "copy", "text": text }).to_string())
                    }
                    Some(ServerMsg::Open { url }) => {
                        Message::text(json!({ "t": "open", "url": url }).to_string())
                    }
                    Some(ServerMsg::Bell) => Message::text(r#"{"t":"bell"}"#),
                    Some(ServerMsg::Exit { reason }) => return Ok(reason),
                    Some(ServerMsg::Detached { .. }) => return Ok("detached".into()),
                    None => return Ok("TermOS has stopped".into()),
                    // The console's, and the terminal's around a client.
                    Some(_) => continue,
                };
                send(ws, out).await?;
            }
            () = news.notified() => {
                let rows = reader.rows();
                let text = wire::agents(&rows, Instant::now());
                send(ws, Message::text(text)).await?;
                asked.shown(&rows);
            }
            r = changed.changed() => if r.is_err() {
                return Ok("TermOS has stopped".into());
            },
            // By which way it came in may be closed now.
            r = opened.changed() => return Ok(if r.is_ok() && lock(&inner.config).enabled {
                "again".into()
            } else {
                OFF.into()
            }),
            () = tokio::time::sleep_until(over) => continue,
            () = tokio::time::sleep_until(ask_at) => {
                if !heard {
                    return Err("the connection is gone");
                }
                heard = false;
                ask_at = tokio::time::Instant::now() + ASK_EVERY;
                send(ws, Message::Ping(Bytes::new())).await?;
            }
        }
    }
}

/// Gives the user's answer: to a question that is on their page, whole, and
/// was there before they pressed (D-144).
fn answer(inner: &Inner, asked: &mut Asked, q: u64, word: &str) -> Result<(), &'static str> {
    let given = wire::answer(word).ok_or("that is no answer")?;
    asked.takes(q)?;
    let rows = inner.agents.rows();
    let question = rows
        .iter()
        .filter_map(|r| r.question.as_ref())
        .find(|x| x.id().get() == q)
        .ok_or(LATE)?;
    if !question.can_answer() {
        return Err("that can only be answered where it is asked");
    }
    inner.agents.answer(question.id(), given).map_err(|_| LATE)
}
