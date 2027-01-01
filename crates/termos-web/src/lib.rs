// SPDX-License-Identifier: GPL-3.0-or-later
//! TermOS in a browser (M12c, D-184): the page, the devices that sign in with
//! a one-time code, links to look at one session, and notifications.
//!
//! It runs in the server and sees it through [`Desk`], so that this crate
//! needs nothing of the shell: the `termos` binary joins the two. Nothing
//! listens unless `[web] enabled` says so.
//!
//! - [`auth`]: who may come in, and what each may do.
//! - [`names`]: by which names TermOS answers, and to whom.
//! - [`gate`]: the listeners, and what a request gets.
//! - [`live`]: one page that is open: the screen there, input and answers
//!   back.
//! - [`wire`]: what the two say to each other.
//! - [`push`], [`alerts`]: notifications.
//! - [`keys`]: the page's own keys.
//! - [`window`]: the window where the user adds devices and links.

pub mod alerts;
pub mod auth;
pub mod gate;
pub mod keys;
pub mod live;
pub mod names;
pub mod push;
pub mod window;
pub mod wire;

use std::future::Future;
use std::pin::Pin;

use termos_core::proto::{ClientMsg, ServerMsg};
use tokio::sync::mpsc::UnboundedReceiver;

pub use auth::Rights;
pub use gate::Web;

pub type Later<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// What a page tells the server it is joined to.
#[derive(Debug)]
pub enum ToServer {
    Msg(ClientMsg),
    /// The last frame is on the page; the next one may come.
    Shown,
}

/// A page as the server sees it: a client like any other. Dropped, it is
/// detached.
pub struct Screen {
    pub session: String,
    pub rx: UnboundedReceiver<ServerMsg>,
    pub tell: Box<dyn Fn(ToServer) + Send + Sync>,
}

/// The server, as far as a page needs it.
pub trait Desk: Send + Sync {
    /// A client of `session` (`None`: the one used last). `watches`: it gets
    /// the screen, and nothing it sends counts.
    fn attach(&self, session: Option<String>, watches: bool) -> Later<'_, Result<Screen, String>>;
    /// Tells the user something, in every session.
    fn say(&self, text: String);
    /// The sessions: an id of each that no other one gets, and its name.
    fn sessions(&self) -> Later<'_, Vec<(String, String)>>;
}
