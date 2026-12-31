// SPDX-License-Identifier: GPL-3.0-or-later
//! The plans of this computer (M12f, D-179): those that run, with or without a
//! window, and those that wait.
//!
//! One TermOS at a time starts what waits: the one that holds `queue.lock`.
//! Others, and `termos harness`, write a plan's file and touch `poke`; the
//! owner's thread sleeps until somebody does, a run ends, or a plan's time has
//! come. With nothing to wait for it has no timer.
//!
//! Its turn comes when no other plan is at work: they would share the same
//! limits.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

use termos_core::app::AppAttention;
use termos_core::watch::ConfigWatcher;
use termos_devkit::lock::{self, Held};
use termos_devkit::worktrees;
use tokio::sync::mpsc;

use crate::helper::Known;
use crate::kept::{self, Kept, Stand, Start, Store};
use crate::runner::{Context, Harness, Phase, reaches};

/// Everything a plan of this folder runs with, by the settings as they are now.
pub type Make = Arc<dyn Fn(&Path) -> Result<Context, String> + Send + Sync>;

/// The plans that this program has, and the folder of all.
#[derive(Clone)]
pub struct Plans(Arc<Inner>);

struct Inner {
    store: Store,
    /// Those that run or are paused here.
    open: Mutex<BTreeMap<String, Harness>>,
    make: OnceLock<Make>,
    /// To the thread that starts what waits.
    wake: Mutex<Option<mpsc::UnboundedSender<()>>>,
    /// Who shows the plans.
    watched: Mutex<Watched>,
    /// Tells the user of one without a window, and what they were told of each.
    tell: OnceLock<Tell>,
    told: Mutex<BTreeMap<String, AppAttention>>,
    helpers: Mutex<Vec<Known>>,
}

/// Tells the user something; whether it is that they are needed.
pub type Tell = Arc<dyn Fn(String, bool) + Send + Sync>;

type Show = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct Watched {
    last: u64,
    all: BTreeMap<u64, Show>,
}

/// For as long as this is there, somebody is told of changes.
pub struct Watch(Plans, u64);

impl Drop for Watch {
    fn drop(&mut self) {
        if let Ok(mut w) = self.0.0.watched.lock() {
            w.all.remove(&self.1);
        }
    }
}

impl std::fmt::Debug for Plans {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Plans")
    }
}

/// Why a plan does not go on when the user said "not now".
const NOT_NOW: &str = "you said not now";

/// What the queue does next.
#[derive(Debug, PartialEq, Eq)]
enum Next {
    /// This plan starts, on top of that branch.
    Start(String, Option<String>),
    /// It cannot start by itself any more: why.
    Hold(String, String),
    /// Nothing before this time (`None`: before something changes).
    Sleep(Option<i64>),
}

/// Whose turn it is. `all` in the queue's order.
fn next(all: &[Kept], busy: bool, now: i64) -> Next {
    let mut soonest: Option<i64> = None;
    for k in all
        .iter()
        .filter(|k| k.stand == Stand::Queued && k.held.is_none())
    {
        let base = match &k.start {
            Start::Turn => None,
            Start::At(t) if *t <= now => None,
            Start::At(t) => {
                soonest = Some(soonest.map_or(*t, |s| s.min(*t)));
                continue;
            }
            Start::After(id) => match all.iter().find(|o| o.id == *id) {
                None => return Next::Hold(k.id.clone(), format!("the plan {id} is gone")),
                Some(o) => match o.stand {
                    Stand::Finished { failed: 0 } if o.project == k.project => o.branch.clone(),
                    Stand::Finished { failed: 0 } => None,
                    Stand::Finished { .. } => {
                        let why = format!("the plan {id} did not finish all of its tasks");
                        return Next::Hold(k.id.clone(), why);
                    }
                    _ => continue,
                },
            },
        };
        if !busy {
            return Next::Start(k.id.clone(), base);
        }
    }
    Next::Sleep(soonest)
}

impl Plans {
    pub fn new(state_dir: &Path) -> Self {
        Self(Arc::new(Inner {
            store: Store::new(state_dir),
            open: Mutex::default(),
            make: OnceLock::new(),
            wake: Mutex::default(),
            watched: Mutex::default(),
            tell: OnceLock::new(),
            told: Mutex::default(),
            helpers: Mutex::default(),
        }))
    }

    pub fn store(&self) -> &Store {
        &self.0.store
    }

    /// The run of the plan `id` in this program.
    pub fn get(&self, id: &str) -> Option<Harness> {
        self.0.open.lock().ok()?.get(id).cloned()
    }

    pub(crate) fn hold(&self, h: Harness) {
        let id = h.view.lock().map(|v| v.id.clone()).unwrap_or_default();
        if let Ok(mut open) = self.0.open.lock() {
            open.insert(id, h);
        }
        self.changed();
    }

    /// Calls `show` whenever a plan changes, from any thread: it must not wait.
    pub fn watch(&self, show: impl Fn() + Send + Sync + 'static) -> Watch {
        let mut n = 0;
        if let Ok(mut w) = self.0.watched.lock() {
            w.last += 1;
            n = w.last;
            w.all.insert(n, Arc::new(show));
        }
        Watch(self.clone(), n)
    }

    /// The user is told by `tell` when a plan without a window needs them, or
    /// is done.
    pub fn tells(&self, tell: Tell) {
        let _ = self.0.tell.set(tell);
    }

    fn tell(&self) {
        let Some(tell) = self.0.tell.get() else {
            return;
        };
        let open = self.0.open.lock();
        let open: Vec<(String, Harness)> = open
            .map(|o| o.iter().map(|(id, h)| (id.clone(), h.clone())).collect())
            .unwrap_or_default();
        for (id, h) in open {
            // A window says it itself.
            let says = h.view.lock().ok().and_then(|v| {
                let what = v.attention().filter(|_| h.place().is_none());
                Some((v.goal.clone(), what?))
            });
            let Ok(mut told) = self.0.told.lock() else {
                return;
            };
            let Some((goal, what)) = says else {
                told.remove(&id);
                continue;
            };
            if told.get(&id) == Some(&what) {
                continue;
            }
            told.insert(id, what.clone());
            drop(told);
            let goal = crate::events::masked_line(&goal, 50);
            let (AppAttention::NeedsYou(m) | AppAttention::Failed(m) | AppAttention::Done(m)) =
                &what;
            let needed = !matches!(what, AppAttention::Done(_));
            tell(
                format!("Plan \u{201c}{goal}\u{201d}: {m} (plans.open)"),
                needed,
            );
        }
    }

    pub(crate) fn changed(&self) {
        self.tell();
        let all = self.0.watched.lock();
        let all: Vec<Show> = all
            .map(|w| w.all.values().cloned().collect())
            .unwrap_or_default();
        for show in all {
            show();
        }
    }

    pub(crate) fn release(&self, id: &str) {
        // Dropped outside of the lock: its end can ask for something here.
        let gone = self.0.open.lock().ok().and_then(|mut o| o.remove(id));
        if let Some(h) = gone {
            self.ended(&h);
        }
        self.wake();
    }

    /// The user does not want it to go on now.
    pub(crate) fn put_off(&self, id: &str) {
        let done = self.0.store.change(id, |k| {
            k.held = Some(NOT_NOW.to_owned());
        });
        if let Err(e) = done {
            tracing::warn!("harness: the plan {id} cannot be put off: {e}");
        }
        self.release(id);
    }

    fn wake(&self) {
        self.changed();
        if let Ok(w) = self.0.wake.lock()
            && let Some(w) = w.as_ref()
        {
            let _ = w.send(());
        }
    }

    /// The files have changed: whoever starts what waits looks again, here or in
    /// another program.
    pub fn poke(&self) {
        self.wake();
        let file = self.0.store.dir().join("poke");
        let text = jiff::Timestamp::now().to_string();
        if let Err(e) = lock::write_whole(&file, text.as_bytes()) {
            tracing::warn!("harness: nobody is told of a plan: {e}");
        }
    }

    /// Whether a plan is at work here: what waits by itself for a limit is.
    fn busy(&self) -> bool {
        let open = self.0.open.lock();
        open.is_ok_and(|open| {
            open.values().any(|h| {
                let at_work =
                    |p: &Phase| matches!(p, Phase::Running | Phase::Paused { waits: true, .. });
                h.view.lock().is_ok_and(|v| at_work(&v.phase))
            })
        })
    }

    /// Takes up a plan that nobody works on: it goes on, or asks. With `now` it
    /// goes on at once.
    pub fn take(&self, id: &str, now: bool) -> Result<Harness, String> {
        if let Some(h) = self.get(id) {
            if now {
                h.go_on();
            }
            return Ok(h);
        }
        self.pick_up(id, None, now)
    }

    fn pick_up(&self, id: &str, base: Option<String>, now: bool) -> Result<Harness, String> {
        let store = &self.0.store;
        let held = match store.hold(id) {
            Ok(Some(h)) => h,
            Ok(None) => return Err("another TermOS works on it".into()),
            Err(e) => return Err(e.to_string()),
        };
        let mut k = store.load(id).map_err(|e| e.to_string())?;
        k.held = None;
        if base.is_some() {
            k.base = base;
        }
        if !k.project.is_dir() {
            return Err(format!("{} is not there", k.project.display()));
        }
        let ctx = self.context(&k.project)?;
        let h = Harness::pick_up(ctx, &k, held).map_err(|e| e.to_string())?;
        // Before its own thread does it: whose turn it is depends on it.
        self.hold(h.clone());
        if now {
            h.go_on();
        }
        Ok(h)
    }

    /// What a plan of `project` runs with.
    pub(crate) fn context(&self, project: &Path) -> Result<Context, String> {
        let make = self.0.make.get().ok_or("no plan can run here")?;
        Ok(Context {
            plans: Some(self.clone()),
            ..make(project)?
        })
    }

    pub(crate) fn helpers(&self) -> std::sync::MutexGuard<'_, Vec<Known>> {
        let helpers = self.0.helpers.lock();
        helpers.unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Lets plans of this program run without a window, by `make`.
    pub fn can_run(&self, make: Make) {
        let _ = self.0.make.set(make);
    }

    /// From now on this program starts what waits, unless another one does.
    pub fn serve(&self) -> std::io::Result<()> {
        let (tx, rx) = mpsc::unbounded_channel();
        let store = self.0.store.clone();
        termos_core::paths::ensure_private_dir(store.dir())?;
        // Told of by another program. Without it, the next start sees it.
        let poked = ConfigWatcher::spawn(&store.dir().join("poke"), tx.clone())
            .inspect_err(|e| tracing::warn!("harness: plans of other programs wait: {e}"));
        if let Ok(mut w) = self.0.wake.lock() {
            *w = Some(tx);
        }
        let plans = self.clone();
        std::thread::Builder::new()
            .name("termos-plans".into())
            .spawn(move || {
                let _poked = poked;
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build();
                match rt {
                    Ok(rt) => rt.block_on(plans.queue(rx)),
                    Err(e) => tracing::warn!("harness: no plan starts by itself: {e}"),
                }
            })?;
        Ok(())
    }

    async fn queue(self, mut rx: mpsc::UnboundedReceiver<()>) {
        let mut owner: Option<Held> = None;
        loop {
            while rx.try_recv().is_ok() {}
            if owner.is_none() {
                let file = self.0.store.dir().join("queue.lock");
                owner = lock::hold(&file).ok().flatten();
                if owner.is_some() {
                    self.0.store.tidy();
                }
            }
            // Another program can have changed something.
            self.changed();
            let until = match owner {
                Some(_) => self.look(),
                None => None,
            };
            tokio::select! {
                told = rx.recv() => if told.is_none() { return },
                () = reaches(until), if until.is_some() => {}
            }
        }
    }

    /// Takes up what was cut off or waits for a limit, and starts what has its
    /// turn; when to look again.
    fn look(&self) -> Option<i64> {
        for k in self.0.store.all() {
            let left = matches!(
                k.stand,
                Stand::Running | Stand::Waits { .. } | Stand::Asks { .. }
            );
            if !left || k.held.is_some() || self.get(&k.id).is_some() {
                continue;
            }
            if self.0.store.is_held(&k.id) {
                // Another program is at it.
                continue;
            }
            if let Err(why) = self.pick_up(&k.id, None, false) {
                self.keep_back(&k.id, why);
            }
        }
        loop {
            match next(&self.0.store.all(), self.busy(), kept::now()) {
                Next::Sleep(until) => return until,
                Next::Hold(id, why) => {
                    if !self.keep_back(&id, why) {
                        return None;
                    }
                }
                Next::Start(id, base) => {
                    // Merged and deleted by now, its work is where the project is.
                    let there = |b: &String| {
                        let k = self.0.store.load(&id).ok();
                        k.is_some_and(|k| {
                            let name = format!("refs/heads/{b}");
                            let args = ["rev-parse", "--verify", "--quiet", &name];
                            worktrees::git(&k.project, &args).is_ok()
                        })
                    };
                    let base = base.filter(there);
                    if let Err(why) = self.pick_up(&id, base, true)
                        && !self.keep_back(&id, why)
                    {
                        return None;
                    }
                }
            }
        }
    }

    /// It does not start by itself; whether that could be written.
    fn keep_back(&self, id: &str, why: String) -> bool {
        tracing::warn!("harness: the plan {id} does not start: {why}");
        let done = self.0.store.change(id, |k| k.held = Some(why));
        self.changed();
        matches!(done, Ok(Some(_)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kept::tests::kept;

    fn plan(id: &str, start: Start) -> Kept {
        Kept { start, ..kept(id) }
    }

    fn over(id: &str, failed: usize) -> Kept {
        Kept {
            stand: Stand::Finished { failed },
            branch: Some(format!("termos/plan-{id}")),
            ..kept(id)
        }
    }

    fn starts(id: &str, base: Option<&str>) -> Next {
        Next::Start(id.into(), base.map(str::to_owned))
    }

    #[test]
    fn one_after_the_other_in_order() {
        let mut all = [plan("a", Start::Turn), plan("b", Start::Turn)];
        assert_eq!(next(&all, false, 0), starts("a", None));
        assert_eq!(next(&all, true, 0), Next::Sleep(None));
        all[0].held = Some("x".into());
        assert_eq!(next(&all, false, 0), starts("b", None));
        all[1].stand = Stand::Running;
        assert_eq!(next(&all, false, 0), Next::Sleep(None));
    }

    #[test]
    fn a_time_is_waited_for_and_then_it_is_its_turn() {
        let all = [plan("a", Start::At(90)), plan("b", Start::At(50))];
        assert_eq!(next(&all, false, 10), Next::Sleep(Some(50)));
        assert_eq!(next(&all, false, 50), starts("b", None));
        assert_eq!(next(&all, true, 60), Next::Sleep(Some(90)));
        assert_eq!(next(&all, false, 100), starts("a", None));
        // Who has to wait does not hold up the others.
        let all = [plan("a", Start::At(90)), plan("b", Start::Turn)];
        assert_eq!(next(&all, false, 10), starts("b", None));
    }

    #[test]
    fn after_another_one_it_builds_on_its_result() {
        let after = || plan("b", Start::After("a".into()));
        let at_work = Kept {
            stand: Stand::Running,
            ..kept("a")
        };
        assert_eq!(next(&[at_work, after()], false, 0), Next::Sleep(None));
        let done = [over("a", 0), after()];
        assert_eq!(next(&done, false, 0), starts("b", Some("termos/plan-a")));
        let elsewhere = Kept {
            project: "/elsewhere".into(),
            ..after()
        };
        assert_eq!(
            next(&[over("a", 0), elsewhere], false, 0),
            starts("b", None)
        );
        for all in [vec![over("a", 2), after()], vec![after()]] {
            assert!(matches!(next(&all, false, 0), Next::Hold(id, _) if id == "b"));
        }
    }
}
