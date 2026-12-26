// SPDX-License-Identifier: GPL-3.0-or-later
//! The download of a model that the start page began (D-153). It belongs to
//! the server, not to the window: it goes on when that closes, and the next
//! one shows how far it is. One at a time: two would only share the line.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use termos_core::app::AppWaker;
use termos_models::cache::{Cache, Progress, PullError};
use termos_models::catalog::Plan;
use termos_models::hub::{Hub, HubError};
use tokio::sync::Notify;

/// How often a window hears of the progress.
const TELL: Duration = Duration::from_millis(500);
/// Before a connection that broke is tried again.
const PAUSE: Duration = Duration::from_secs(3);
/// How often that is done when nothing more comes.
const TRIES: u32 = 5;

/// How it stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    Running,
    Stopped,
    Failed(String),
    /// The model is here.
    Done,
}

/// A download, as a window shows it.
#[derive(Debug, Clone)]
pub struct Download {
    pub plan: Arc<Plan>,
    pub done: u64,
    pub total: u64,
    pub state: State,
}

struct Running {
    download: Download,
    stop: Arc<Notify>,
}

#[derive(Default)]
struct Inner {
    now: Option<Running>,
    windows: Vec<(u64, AppWaker)>,
    next: u64,
}

/// The server's download, shared by its windows.
#[derive(Clone, Default)]
pub struct Downloads(Arc<Mutex<Inner>>);

impl std::fmt::Debug for Downloads {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Downloads").field(&self.now()).finish()
    }
}

/// A window that watches; it stops with this.
pub struct Watch {
    downloads: Downloads,
    id: u64,
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.downloads.lock().windows.retain(|(w, _)| *w != self.id);
    }
}

impl Downloads {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        // Plain data: a panic elsewhere leaves nothing half done.
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The last one, also when it has ended.
    pub fn now(&self) -> Option<Download> {
        self.lock().now.as_ref().map(|r| r.download.clone())
    }

    /// Wakes the window whenever there is something new.
    pub fn watch(&self, waker: AppWaker) -> Watch {
        let mut inner = self.lock();
        inner.next += 1;
        let id = inner.next;
        inner.windows.push((id, waker));
        Watch {
            downloads: self.clone(),
            id,
        }
    }

    fn change(&self, f: impl FnOnce(&mut Download)) {
        let mut inner = self.lock();
        if let Some(r) = &mut inner.now {
            f(&mut r.download);
        }
        let windows = inner.windows.clone();
        drop(inner);
        for (_, w) in windows {
            w.wake();
        }
    }

    /// Ends it. What is there stays: the next start goes on from it.
    pub fn stop(&self) {
        if let Some(r) = &self.lock().now {
            r.stop.notify_one();
        }
    }

    /// Fetches the files of `plan` into `cache`; nothing new begins when that
    /// is what is being done already. `ended` runs on the
    /// download's own thread, once it is done or has failed; not when the
    /// user stopped it.
    pub fn start(
        &self,
        hub: Hub,
        cache: Cache,
        plan: Arc<Plan>,
        ended: impl FnOnce(&Download) + Send + 'static,
    ) -> Result<(), String> {
        let stop = Arc::new(Notify::new());
        {
            let mut inner = self.lock();
            if let Some(r) = &inner.now
                && r.download.state == State::Running
            {
                let now = &r.download.plan;
                if (&now.repo, &now.kind) == (&plan.repo, &plan.kind) {
                    return Ok(());
                }
                return Err(format!(
                    "{} is still being downloaded: wait for it, or stop it first",
                    r.download.plan.repo
                ));
            }
            inner.now = Some(Running {
                download: Download {
                    done: 0,
                    total: plan.bytes(),
                    plan: Arc::clone(&plan),
                    state: State::Running,
                },
                stop: Arc::clone(&stop),
            });
        }
        let all = self.clone();
        let run = move || {
            let state = all.fetch(&hub, &cache, &plan, &stop);
            let told = state != State::Stopped;
            all.change(|d| d.state = state);
            if told && let Some(d) = all.now() {
                ended(&d);
            }
        };
        std::thread::Builder::new()
            .name("model-download".into())
            .spawn(run)
            .map(|_| ())
            .map_err(|e| {
                let why = format!("cannot start the download: {e}");
                self.change(|d| d.state = State::Failed(why.clone()));
                why
            })
    }

    /// One that stands so, for how a window shows it.
    #[cfg(test)]
    pub(crate) fn pretend(&self, download: Download) {
        self.lock().now = Some(Running {
            download,
            stop: Arc::new(Notify::new()),
        });
    }

    fn fetch(&self, hub: &Hub, cache: &Cache, plan: &Plan, stop: &Notify) -> State {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build();
        let rt = match rt {
            Ok(rt) => rt,
            Err(e) => return State::Failed(format!("cannot start the download: {e}")),
        };
        rt.block_on(async {
            tokio::select! {
                biased;
                () = stop.notified() => State::Stopped,
                went = self.pull(hub, cache, plan) => match went {
                    Ok(()) => State::Done,
                    Err(e) => State::Failed(why(&e)),
                },
            }
        })
    }

    async fn pull(&self, hub: &Hub, cache: &Cache, plan: &Plan) -> Result<(), PullError> {
        let mut before = 0;
        for file in &plan.files {
            let mut tries = 0;
            let mut most = 0;
            loop {
                let mut told = None::<Instant>;
                let mut on = |p: Progress| {
                    if p.done > most {
                        // It moves: a break now is a new one.
                        tries = if p.done > p.resumed { 0 } else { tries };
                        most = p.done;
                    }
                    let due = told.is_none_or(|t| t.elapsed() >= TELL);
                    if due || p.done == p.total {
                        told = Some(Instant::now());
                        self.change(|d| d.done = before + p.done);
                    }
                };
                let went = cache.pull(hub, &plan.repo, &plan.commit, file, &mut on);
                match went.await {
                    Ok(_) => break,
                    Err(PullError::Hub(HubError::Network(e))) if tries < TRIES => {
                        tries += 1;
                        tracing::info!("{}: {e}; trying again", plan.repo);
                        tokio::time::sleep(PAUSE).await;
                    }
                    Err(e) => return Err(e),
                }
            }
            before += file.size;
        }
        cache.set_ref(&plan.repo, &plan.revision, &plan.commit)
    }
}

/// Why it ended, for a window: "run the same command" is for a shell.
fn why(e: &PullError) -> String {
    match e {
        PullError::Hub(HubError::Network(_)) => {
            "the connection broke off. What is here stays, and the download goes on from there"
                .into()
        }
        PullError::Hub(HubError::Gated { url, .. }) => format!(
            "its owner gives the files only to people who asked for them at {url}. TermOS then \
             needs a token of your account there: docs/models.md says how it gets one"
        ),
        PullError::Checksum { .. } | PullError::Size { .. } => {
            "what came was not what the Hub promised, so it was deleted. Try again".into()
        }
        PullError::Full => {
            "the disk is full. What is here stays: make room, then go on from there".into()
        }
        PullError::Busy { .. } => {
            "another window or program is downloading it already. Wait for that, then go on".into()
        }
        PullError::Io(e) => format!("it cannot be written to the disk: {e}"),
        e => e.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A window has no command that could be run again.
    #[test]
    fn why_it_ended_is_said_for_a_window() {
        let path = || "m.gguf".to_owned();
        for (e, said) in [
            (
                PullError::Hub(HubError::Network("run the same command".into())),
                "goes on from there",
            ),
            (PullError::Full, "make room"),
            (PullError::Busy { path: path() }, "Wait for that"),
            (
                PullError::Size {
                    path: path(),
                    expected: 1,
                    got: 2,
                },
                "Try again",
            ),
            (
                PullError::Io("Permission denied".into()),
                "written to the disk: Permission denied",
            ),
        ] {
            let why = why(&e);
            assert!(why.contains(said) && !why.contains("command"), "{why}");
        }
    }
}
