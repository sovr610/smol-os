// SPDX-License-Identifier: GPL-3.0-or-later
//! Requests to a server the user is signed in to (D-161).
//!
//! rmcp could renew tokens by itself. It would ask the service four questions
//! first in each window, forget the tokens when an answer is another than
//! before, and renew them again in the second window that waited. So here:
//! the tokens are read anew for each request, since another window's renewal
//! can end them at once; whoever renews holds the lock, and looks first
//! whether somebody was faster; and a renewal goes on when the call that
//! wanted it is cancelled, for the old tokens are used up by then.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use futures_util::stream::BoxStream;
use http::{HeaderName, HeaderValue};
use rmcp::model::ClientJsonRpcMessage;
use rmcp::transport::auth::AuthError;
use rmcp::transport::streamable_http_client::{
    AuthRequiredError, SseError, StreamableHttpClient, StreamableHttpError,
    StreamableHttpPostResponse, StreamableHttpResponseLimits,
};
use secrecy::{ExposeSecret, SecretString};
use sse_stream::Sse;

use super::oauth::{self, NotRenewed};
use super::tokens::{Entry, SignIns, Tokens};
use crate::secrets::SecretError;

/// How long the end of a session waits for a renewal.
const PATIENCE: Duration = Duration::from_secs(10);

/// The sign-in to one server, for one session.
pub(super) struct Keeper {
    name: String,
    url: String,
    sign_ins: Arc<SignIns>,
    /// Held while the tokens are renewed.
    renewing: Arc<tokio::sync::Mutex<()>>,
    /// Those that were used here, for the session's redactor.
    used: Mutex<Vec<SecretString>>,
    /// Renewed ones that could not be stored. The stored ones are used up.
    unsaved: Mutex<Option<Unsaved>>,
    /// A renewed one that the server did not take either: more of them would
    /// not help.
    useless: Mutex<Option<SecretString>>,
    /// Why a request was not made, in words for the user.
    trouble: Mutex<Option<String>>,
}

struct Unsaved {
    tokens: Tokens,
    /// The sign-in they belong to ([`super::tokens::Mark::id`]).
    sign_in: String,
}

impl std::fmt::Debug for Keeper {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Keeper({})", self.name)
    }
}

fn lock<T>(of: &Mutex<T>) -> MutexGuard<'_, T> {
    // Whatever panicked, these are whole.
    of.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Why there is no token.
enum No {
    /// The user has to sign in.
    SignIn,
    Failed(String),
}

impl From<SecretError> for No {
    fn from(e: SecretError) -> Self {
        Self::Failed(e.to_string())
    }
}

impl Keeper {
    pub(super) fn new(name: &str, url: &str, sign_ins: Arc<SignIns>) -> Self {
        Self {
            name: name.to_owned(),
            url: url.to_owned(),
            sign_ins,
            renewing: Arc::default(),
            used: Mutex::default(),
            unsaved: Mutex::default(),
            useless: Mutex::default(),
            trouble: Mutex::default(),
        }
    }

    /// Why the last request was not made, when it was for the sign-in.
    pub(super) fn trouble(&self) -> Option<String> {
        lock(&self.trouble).take()
    }

    /// The tokens that were not asked for before.
    pub(super) fn new_secrets(&self) -> Vec<SecretString> {
        std::mem::take(&mut lock(&self.used))
    }

    /// The same for `secrets`, and they are still new afterwards.
    pub(super) fn adds_new_secrets(&self, secrets: &mut crate::redact::Redactor) {
        lock(&self.used).iter().for_each(|s| secrets.add(s));
    }

    /// Waits for a renewal that is on its way: its tokens would be lost, and
    /// the old ones are used up.
    pub(super) async fn settle(&self) {
        if tokio::time::timeout(PATIENCE, self.renewing.lock())
            .await
            .is_err()
        {
            tracing::warn!("the sign-in to {} was still being renewed", self.name);
        }
    }

    /// The access token of now. `refused`: one the server did not take.
    async fn token(self: &Arc<Self>, refused: Option<&SecretString>) -> Result<SecretString, No> {
        let good = |t: &Tokens| {
            let same = |r: &SecretString| r.expose_secret() == t.access.expose_secret();
            t.is_fresh() && !refused.is_some_and(same)
        };
        let (keeper, before) = (Arc::clone(self), refused.cloned());
        let entry = off_the_loop(move || keeper.load()).await?;
        let tokens = if good(&entry.tokens) {
            entry.tokens
        } else if entry.tokens.refresh.is_none() {
            return Err(No::SignIn);
        } else {
            let renewal = Arc::clone(self).renewed(before);
            // In a task of its own: a cancelled call does not end it.
            let done = tokio::spawn(renewal).await;
            done.map_err(|e| No::Failed(e.to_string()))??
        };
        let mut used = lock(&self.used);
        used.push(tokens.access.clone());
        used.extend(tokens.refresh);
        Ok(tokens.access)
    }

    fn load(&self) -> Result<Entry, No> {
        let mark = self.sign_ins.mark(&self.name);
        let unsaved = {
            let mut unsaved = lock(&self.unsaved);
            // Since then the user has signed out, or in anew.
            let is_of = |u: &Unsaved| mark.as_ref().is_some_and(|m| m.id == u.sign_in);
            unsaved.take_if(|u| !is_of(u));
            unsaved.as_ref().map(|u| u.tokens.clone())
        };
        // The service has said no to it: it is not asked once more.
        if unsaved.is_none() && mark.is_none_or(|m| m.is_over()) {
            return Err(No::SignIn);
        }
        let entry = self.sign_ins.load(&self.name, &self.url)?;
        let mut entry = entry.ok_or(No::SignIn)?;
        entry.tokens = unsaved.unwrap_or(entry.tokens);
        Ok(entry)
    }

    async fn renewed(self: Arc<Self>, refused: Option<SecretString>) -> Result<Tokens, No> {
        let _here = Arc::clone(&self.renewing).lock_owned().await;
        let keeper = Arc::clone(&self);
        let (held, mut entry) = off_the_loop(move || {
            let held = keeper.sign_ins.hold(&keeper.name)?;
            Ok((held, keeper.load()?))
        })
        .await?;
        let old = &entry.tokens;
        let same = |r: &SecretString| r.expose_secret() == old.access.expose_secret();
        if old.is_fresh() && !refused.as_ref().is_some_and(same) {
            // Another window was faster.
            return Ok(entry.tokens);
        }
        entry.tokens = match oauth::renew(&entry).await {
            Ok(tokens) => tokens,
            Err(NotRenewed::Failed(why)) => {
                return Err(No::Failed(format!("its sign-in was not renewed: {why}")));
            }
            Err(no @ (NotRenewed::Ended | NotRenewed::Unknown)) => {
                let keeper = Arc::clone(&self);
                off_the_loop(move || {
                    let (name, all) = (&keeper.name, &keeper.sign_ins);
                    all.has_ended(name);
                    // The next sign-in would use the registration again.
                    if matches!(no, NotRenewed::Unknown) {
                        all.forget_held(name, &held)?;
                    }
                    drop(held);
                    Ok(())
                })
                .await?;
                return Err(No::SignIn);
            }
        };
        let keeper = Arc::clone(&self);
        off_the_loop(move || {
            let (name, all) = (&keeper.name, &keeper.sign_ins);
            let saved = all.save(name, &entry, &held);
            let unsaved = saved.is_err().then(|| Unsaved {
                tokens: entry.tokens.clone(),
                sign_in: all.mark(name).map(|m| m.id).unwrap_or_default(),
            });
            let before = std::mem::replace(&mut *lock(&keeper.unsaved), unsaved);
            match saved {
                Ok(()) if before.is_some() => {
                    // The others were told that it is over.
                    if let Err(e) = all.signed_in(name, &entry) {
                        tracing::warn!("cannot note that the sign-in to {name} goes on: {e}");
                    }
                }
                Ok(()) => {}
                Err(e) => {
                    // This session goes on with them. The others cannot.
                    tracing::warn!("the renewed sign-in to {name} was not kept: {e}");
                    all.has_ended(name);
                }
            }
            Ok(entry.tokens)
        })
        .await
    }
}

/// The keyring and the lock can keep one waiting.
async fn off_the_loop<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, No> + Send + 'static,
) -> Result<T, No> {
    let done = tokio::task::spawn_blocking(f).await;
    done.map_err(|e| No::Failed(e.to_string()))?
}

/// An HTTP client whose requests have the token of the moment.
#[derive(Clone)]
pub(super) struct Signed {
    pub http: reqwest::Client,
    pub keeper: Arc<Keeper>,
}

type Failure = StreamableHttpError<reqwest::Error>;
type Events = BoxStream<'static, Result<Sse, SseError>>;
type Headers = HashMap<HeaderName, HeaderValue>;

impl Signed {
    /// Makes a request, and once more with a new token when the server does not
    /// take the first.
    async fn with_token<T, F>(&self, ask: impl Fn(Option<String>) -> F) -> Result<T, Failure>
    where
        F: Future<Output = Result<T, Failure>>,
    {
        let plain = |t: &SecretString| Some(t.expose_secret().to_owned());
        let sent = match self.keeper.token(None).await {
            Ok(token) => token,
            Err(no) => return Err(self.without(no)),
        };
        let refusal = match ask(plain(&sent)).await {
            Err(e) if is_refused(&e) => e,
            done => return done,
        };
        let is_sent = |t: &SecretString| t.expose_secret() == sent.expose_secret();
        if lock(&self.keeper.useless).as_ref().is_some_and(is_sent) {
            return Err(refusal);
        }
        let token = match self.keeper.token(Some(&sent)).await {
            Ok(token) => token,
            Err(No::SignIn) => return Err(refusal),
            Err(no) => return Err(self.without(no)),
        };
        let done = ask(plain(&token)).await;
        if done.as_ref().is_err_and(is_refused) {
            *lock(&self.keeper.useless) = Some(token);
        }
        done
    }

    fn without(&self, no: No) -> Failure {
        match no {
            // As if the server had said so.
            No::SignIn => Failure::AuthRequired(AuthRequiredError::new("Bearer".into())),
            No::Failed(why) => {
                *lock(&self.keeper.trouble) = Some(why.clone());
                Failure::Auth(AuthError::CredentialStoreError(why))
            }
        }
    }
}

/// Whether the server did not take the token. Not all say it with a header.
fn is_refused(e: &Failure) -> bool {
    match e {
        Failure::AuthRequired(_) => true,
        Failure::UnexpectedServerResponse(text) => super::is_401(text),
        Failure::Client(e) => e.status() == Some(reqwest::StatusCode::UNAUTHORIZED),
        _ => false,
    }
}

impl StreamableHttpClient for Signed {
    type Error = reqwest::Error;

    async fn post_message(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        _auth: Option<String>,
        headers: Headers,
    ) -> Result<StreamableHttpPostResponse, Failure> {
        let limits = StreamableHttpResponseLimits::default();
        self.post_message_with_response_limits(uri, message, session_id, None, headers, limits)
            .await
    }

    async fn post_message_with_response_limits(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        _auth: Option<String>,
        headers: Headers,
        limits: StreamableHttpResponseLimits,
    ) -> Result<StreamableHttpPostResponse, Failure> {
        self.with_token(|token| {
            self.http.post_message_with_response_limits(
                Arc::clone(&uri),
                message.clone(),
                session_id.clone(),
                token,
                headers.clone(),
                limits,
            )
        })
        .await
    }

    async fn delete_session(
        &self,
        uri: Arc<str>,
        session_id: Arc<str>,
        _auth: Option<String>,
        headers: Headers,
    ) -> Result<(), Failure> {
        self.with_token(|token| {
            let (uri, session_id) = (Arc::clone(&uri), Arc::clone(&session_id));
            self.http
                .delete_session(uri, session_id, token, headers.clone())
        })
        .await
    }

    async fn get_stream(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        _auth: Option<String>,
        headers: Headers,
    ) -> Result<Events, Failure> {
        let most = StreamableHttpResponseLimits::default().max_sse_event_size;
        self.get_stream_with_max_sse_event_size(uri, session_id, last_event_id, None, headers, most)
            .await
    }

    async fn get_stream_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        _auth: Option<String>,
        headers: Headers,
        max_sse_event_size: usize,
    ) -> Result<Events, Failure> {
        self.with_token(|token| {
            self.http.get_stream_with_max_sse_event_size(
                Arc::clone(&uri),
                session_id.clone(),
                last_event_id.clone(),
                token,
                headers.clone(),
                max_sse_event_size,
            )
        })
        .await
    }
}
