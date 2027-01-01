// SPDX-License-Identifier: GPL-3.0-or-later
//! The terminal frontend: owns the user's terminal, turns its input into
//! [`ClientMsg`]s and server frames into escape sequences.

use std::io::{self, Write};
use std::time::Duration;

use crossterm::terminal::{self, EnterAlternateScreen, LeaveAlternateScreen};
use termos_core::proto::{ClientMsg, PROTOCOL_VERSION, ServerMsg};
use termos_core::status::Status;
use termos_core::transport::ClientEnd;
use termos_render::caps::Caps;
use termos_render::encode::{Encoder, osc52_copy, set_title};
use termos_render::probe::Replies;
use termos_term::program_status::{MAX_MSG, Message, Record, plain};

use crate::term_input::{self, Incoming, KITTY_POP, KITTY_PUSH, MODES_OFF, MODES_ON};

/// Puts the terminal into desktop mode and restores it on drop (also when
/// unwinding from a panic).
pub(crate) struct TerminalGuard {
    kitty_keyboard: bool,
    program_status: bool,
}

impl TerminalGuard {
    /// Raw mode (and VT input mode on Windows), then the capability probe
    /// (when `probe` gives a timeout), then desktop mode. Returns the
    /// probe's replies.
    pub(crate) fn enter(
        out: &mut impl Write,
        probe: Option<Duration>,
    ) -> io::Result<(Self, Replies)> {
        terminal::enable_raw_mode()?;
        if let Err(e) = term_input::enable_vt_input() {
            let _ = terminal::disable_raw_mode();
            return Err(e);
        }
        let replies = match probe {
            Some(timeout) => match crate::probe::run(out, timeout) {
                Ok((r, _)) => r,
                Err(e) => {
                    tracing::warn!("capability probe failed: {e}");
                    Replies::default()
                }
            },
            None => Replies::default(),
        };
        let kitty_keyboard = replies.kitty_keyboard.is_some();
        crossterm::execute!(out, EnterAlternateScreen)?;
        out.write_all(MODES_ON)?;
        if kitty_keyboard {
            out.write_all(KITTY_PUSH)?;
        }
        out.flush()?;
        let guard = Self {
            kitty_keyboard,
            program_status: replies.program_status,
        };
        Ok((guard, replies))
    }

    pub(crate) fn kitty_keyboard(&self) -> bool {
        self.kitty_keyboard
    }

    pub(crate) fn program_status(&self) -> bool {
        self.program_status
    }
}

/// Undoes everything [`TerminalGuard::enter`] did; safe to call twice.
/// `program_status`: the terminal was told of the agents.
pub(crate) fn restore_terminal(kitty_keyboard: bool, program_status: bool) {
    let mut out = io::stdout();
    if program_status {
        let _ = out.write_all(status_sequence(None).as_bytes());
    }
    if kitty_keyboard {
        let _ = out.write_all(KITTY_POP);
    }
    let _ = out.write_all(MODES_OFF);
    let _ = crossterm::execute!(out, LeaveAlternateScreen);
    // Reset attributes, show the cursor and restore the default cursor shape.
    let _ = out.write_all(b"\x1b[0m\x1b[?25h\x1b[0 q");
    let _ = out.flush();
    term_input::restore_console();
    let _ = terminal::disable_raw_mode();
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal(self.kitty_keyboard, self.program_status);
    }
}

/// What TermOS says of itself to the terminal around it (OSC 7501).
fn status_sequence(status: Option<Status>) -> String {
    match status {
        None => Message::Clear(None),
        Some(s) => {
            let mut r = Record::new(s.state);
            r.kind = s.kind;
            r.progress = s.progress;
            r.app = Some("termos".into());
            r.msg = Some(plain(&s.text, MAX_MSG)).filter(|m| !m.is_empty());
            Message::Set(None, r)
        }
    }
    .sequence()
}

/// Terminal size changes: SIGWINCH on Unix; on Windows they come with the
/// console's input records instead.
struct Resizes {
    #[cfg(unix)]
    winch: Option<tokio::signal::unix::Signal>,
}

impl Resizes {
    fn new() -> io::Result<Self> {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            Ok(Self {
                winch: Some(signal(SignalKind::window_change())?),
            })
        }
        #[cfg(not(unix))]
        Ok(Self {})
    }

    async fn next(&mut self) {
        #[cfg(unix)]
        if let Some(winch) = &mut self.winch {
            if winch.recv().await.is_some() {
                return;
            }
            self.winch = None;
        }
        std::future::pending::<()>().await;
    }
}

/// How an attached client ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Ended {
    /// Detached from this session; it keeps running.
    Detached(String),
    /// The session or the server ended, for this reason.
    Exited(String),
}

/// How a connection that was lost is made again (`termos remote`, D-184).
pub(crate) trait Again {
    /// Another connection to the same session, as soon as there is one; what
    /// stands in the way for now goes to `say`. An error: there will be none.
    fn connect(
        &self,
        say: tokio::sync::mpsc::UnboundedSender<String>,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<ClientEnd, String>>>>;
}

/// The notice over the first line while the connection is lost.
fn lost_notice(text: &str, cols: u16) -> Vec<u8> {
    let line: String = text.chars().filter(|c| !c.is_control()).collect();
    let line = format!(" {line}  Ctrl+C leaves. ");
    let cut: String = line.chars().take(usize::from(cols)).collect();
    format!("\x1b7\x1b[H\x1b[0;30;43m{cut}\x1b[K\x1b[0m\x1b8").into_bytes()
}

/// Whether the user gives the connection up.
fn leaves(msg: &ClientMsg) -> bool {
    let (ClientMsg::Key(key) | ClientMsg::KeyDetail { key, .. }) = msg else {
        return false;
    };
    *key == termos_core::input::KeyEvent::ctrl('c')
}

/// Runs the frontend until the server detaches it or the session ends.
/// `again`: a connection that is lost is made again.
/// `kitty_keyboard`: the terminal speaks the Kitty keyboard protocol (the
/// client pushed flag 1 on entering), so the flags a pane's program asks
/// for can be set there too.
pub(crate) async fn run(
    mut end: ClientEnd,
    caps: Caps,
    kitty_keyboard: bool,
    typeahead: Vec<ClientMsg>,
    again: Option<&dyn Again>,
    out: &mut impl Write,
) -> io::Result<Ended> {
    let (cols, rows) = terminal::size()?;
    let send = |end: &ClientEnd, msg: ClientMsg| {
        let sent = end.tx.send(msg).is_ok();
        // One that can be made again is seen to end below.
        (sent || again.is_some())
            .then_some(())
            .ok_or_else(|| io::Error::other("the desktop server stopped"))
    };
    let mut lost = None;
    let (say, mut said) = tokio::sync::mpsc::unbounded_channel::<String>();
    send(
        &end,
        ClientMsg::Hello {
            version: PROTOCOL_VERSION,
            caps: caps.clone(),
            cols,
            rows,
        },
    )?;
    for msg in typeahead {
        send(&end, msg)?;
    }
    let mut encoder = Encoder::new(&caps);
    let notify_style = caps.notify_style(std::env::var("TERM_PROGRAM").ok().as_deref());
    let mut images = crate::images::ImageStore::default();
    let mut input = term_input::Reader::start(false)?;
    let mut resizes = Resizes::new()?;
    let mut size = (cols, rows);
    let resized = |end: &ClientEnd, size: &mut (u16, u16)| -> io::Result<()> {
        let now = terminal::size()?;
        if now != *size {
            *size = now;
            send(
                end,
                ClientMsg::Resize {
                    cols: now.0,
                    rows: now.1,
                },
            )?;
        }
        Ok(())
    };
    // Kitty keeps images until told to drop them.
    let leave = |images: &crate::images::ImageStore, out: &mut dyn Write| {
        let _ = out.write_all(images.cleanup());
        let _ = out.flush();
    };
    loop {
        tokio::select! {
            incoming = input.next() => match incoming {
                Some(Incoming::Input(i)) => {
                    if let Some(msg) = term_input::to_msg(i) {
                        if lost.is_none() {
                            send(&end, msg)?;
                        } else if leaves(&msg) {
                            return Ok(Ended::Exited("the connection was lost".into()));
                        }
                    }
                }
                Some(Incoming::Resized) => resized(&end, &mut size)?,
                Some(Incoming::Raw(_)) => {}
                Some(Incoming::Failed(e)) => return Err(e),
                Some(Incoming::Closed) | None => {
                    return Ok(Ended::Exited("the terminal closed".into()));
                }
            },
            () = resizes.next() => resized(&end, &mut size)?,
            Some(text) = said.recv() => if lost.is_some() {
                out.write_all(&lost_notice(&text, size.0))?;
                out.flush()?;
            },
            new = async {
                match lost.as_mut() {
                    Some(new) => new.await,
                    None => std::future::pending().await,
                }
            } => {
                lost = None;
                match new {
                    Ok(new) => end = new,
                    Err(why) => return Ok(Ended::Exited(why)),
                }
                // As a new client: it gets the whole screen.
                size = terminal::size()?;
                encoder = Encoder::new(&caps);
                leave(&images, out);
                images = crate::images::ImageStore::default();
                send(&end, ClientMsg::Hello {
                    version: PROTOCOL_VERSION,
                    caps: caps.clone(),
                    cols: size.0,
                    rows: size.1,
                })?;
            }
            msg = end.rx.recv(), if lost.is_none() => match msg {
                Some(ServerMsg::Frame(f)) => {
                    if let Some(links) = f.links {
                        encoder.set_links(links);
                    }
                    let pixels = images.frame(f.images.as_deref(), f.clear);
                    let bytes =
                        encoder.frame_with_images(f.cols, &f.spans, f.cursor, f.clear, &pixels);
                    out.write_all(bytes)?;
                    out.flush()?;
                }
                Some(ServerMsg::ImageData { id, chunk, last }) => images.data(id, chunk, last),
                Some(ServerMsg::ImageFree { id }) => {
                    let bytes = images.free(id);
                    if !bytes.is_empty() {
                        out.write_all(&bytes)?;
                        out.flush()?;
                    }
                }
                Some(ServerMsg::Clipboard(text)) => {
                    out.write_all(&osc52_copy(&text))?;
                    out.flush()?;
                }
                Some(ServerMsg::KeyboardFlags(flags)) => {
                    if kitty_keyboard {
                        out.write_all(&term_input::kitty_set(flags))?;
                        out.flush()?;
                    }
                }
                Some(ServerMsg::Bell) => {
                    out.write_all(b"\x07")?;
                    out.flush()?;
                }
                Some(ServerMsg::Notify { title, body }) => {
                    // As a system notification, where the terminal shows
                    // them (D-116).
                    if let Some(style) = notify_style {
                        out.write_all(&termos_render::caps::notify_sequence(style, &title, &body))?;
                        out.flush()?;
                    }
                }
                // Not for another computer, which could open any page here.
                Some(ServerMsg::Open { url }) if again.is_none() => crate::opener::open(&url),
                Some(ServerMsg::Open { .. }) => {}
                // The host system locks and sleeps a terminal's machine
                // (D-123); the desktop sends these only to a console.
                Some(
                    ServerMsg::Lock
                    | ServerMsg::Suspend
                    | ServerMsg::Reconfigure
                    | ServerMsg::KeepAwake(_),
                ) => {}
                Some(ServerMsg::Status(s)) => {
                    if caps.program_status {
                        out.write_all(status_sequence(s).as_bytes())?;
                        out.flush()?;
                    }
                }
                Some(ServerMsg::Title(t)) => {
                    out.write_all(&set_title(&t))?;
                    out.flush()?;
                }
                Some(ServerMsg::Exit { reason }) => {
                    leave(&images, out);
                    return Ok(Ended::Exited(reason));
                }
                Some(ServerMsg::Detached { session }) => {
                    leave(&images, out);
                    return Ok(Ended::Detached(session));
                }
                None if let Some(again) = again => {
                    out.write_all(&lost_notice("The connection was lost. Trying again…", size.0))?;
                    out.flush()?;
                    lost = Some(again.connect(say.clone()));
                }
                None => {
                    leave(&images, out);
                    return Ok(Ended::Exited("the server closed the connection".into()));
                }
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_terminal_is_told_in_its_own_protocol() {
        use termos_core::status::{Kind, State};
        let said = status_sequence(Some(Status {
            state: State::Blocked,
            kind: Some(Kind::Permission),
            progress: None,
            text: "claude in 1:api needs you".into(),
        }));
        assert_eq!(
            said,
            "\x1b]7501;state=blocked:app=termos:kind=permission:\
             msg=Y2xhdWRlIGluIDE6YXBpIG5lZWRzIHlvdQ==\x1b\\"
        );
        assert_eq!(status_sequence(None), "\x1b]7501;state=clear\x1b\\");
    }
}
