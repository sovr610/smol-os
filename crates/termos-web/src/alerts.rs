// SPDX-License-Identifier: GPL-3.0-or-later
//! When phones are told of an agent (D-184): it asks, it failed or it is done,
//! and nobody has seen to it for `[web] alert-after` seconds. Who sits at the
//! computer has answered or looked by then.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::json;
use termos_core::agents::{Kind, Row, State};
use termos_core::app::AppWaker;
use termos_core::redact::title;

use crate::gate::{Inner, lock};
use crate::push::{self, PushError};

/// What one notice is about; each is sent once.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct About {
    agent: u64,
    /// The question, or which end of a turn.
    what: Result<u64, Instant>,
}

/// What `row` is worth telling, and since when.
fn about(row: &Row) -> Option<About> {
    let what = match (row.state, &row.question) {
        (State::Asks, Some(q)) => Ok(q.id().get()),
        // A plan tells of its tasks.
        (State::Failed | State::Finished { seen: false }, _)
            if !matches!(row.kind, Kind::Task { .. }) =>
        {
            Err(row.since)
        }
        (State::Asks, None) => Err(row.since),
        _ => return None,
    };
    Some(About {
        agent: row.key.get(),
        what,
    })
}

/// In TermOS's words: who and where, never what it asks.
fn notice(row: &Row) -> String {
    let how = match row.state {
        State::Asks => "needs you",
        State::Failed => "failed",
        _ => "is done",
    };
    let folder = row.folder.as_ref().and_then(|f| f.file_name());
    let folder = folder.map(|f| f.to_string_lossy().into_owned());
    let session = row.place.as_ref().map(|p| p.session.clone());
    let place: Vec<String> = [folder, session].into_iter().flatten().collect();
    json!({
        "title": title(&format!("{} {how}", row.name())),
        "body": title(&place.join(", ")),
        "tag": row.key.get().to_string(),
    })
    .to_string()
}

/// What is due now, and when to look again.
fn due(
    rows: &[Row],
    told: &mut HashSet<About>,
    after: Duration,
    now: Instant,
) -> (Vec<String>, Option<Instant>) {
    let open: Vec<(About, &Row)> = rows.iter().filter_map(|r| Some((about(r)?, r))).collect();
    told.retain(|t| open.iter().any(|(a, _)| a == t));
    let mut out = Vec::new();
    let mut next = None;
    for (a, row) in open {
        let at = row.since + after;
        if told.contains(&a) {
            continue;
        }
        if at <= now {
            told.insert(a);
            out.push(notice(row));
        } else {
            next = Some(next.map_or(at, |n: Instant| n.min(at)));
        }
    }
    (out, next)
}

pub(crate) async fn run(inner: Arc<Inner>) {
    let reader = inner.agents.reader();
    let weak = Arc::downgrade(&inner);
    reader.on_change(AppWaker::new(move || {
        if let Some(i) = weak.upgrade() {
            i.news.notify_one();
        }
    }));
    let mut told = HashSet::new();
    loop {
        let after = {
            let c = lock(&inner.config);
            (c.enabled && c.alert_after > 0).then(|| Duration::from_secs(c.alert_after.into()))
        };
        let devices: Vec<_> = lock(&inner.doors)
            .devices()
            .into_iter()
            .filter_map(|d| Some((d.id, d.push?)))
            .collect();
        let rows = reader.rows();
        // Nobody to tell: what is open now is no news for who comes later.
        let (notices, next) = match after {
            Some(after) if !devices.is_empty() => due(&rows, &mut told, after, Instant::now()),
            _ => {
                told = rows.iter().filter_map(about).collect();
                (Vec::new(), None)
            }
        };
        for (id, to) in devices.iter().filter(|_| !notices.is_empty()) {
            let (inner, to, id) = (Arc::clone(&inner), to.clone(), *id);
            let notices = notices.clone();
            tokio::spawn(async move { tell(&inner, id, &to, &notices).await });
        }
        match next {
            Some(at) => {
                let _ = tokio::time::timeout_at(at.into(), inner.news.notified()).await;
            }
            None => inner.news.notified().await,
        }
    }
}

async fn tell(inner: &Inner, id: u64, to: &push::Subscription, notices: &[String]) {
    let Ok(keys) = inner.keys() else { return };
    #[cfg(feature = "tls")]
    let signer = &keys.signer;
    #[cfg(not(feature = "tls"))]
    let signer = {
        let _ = keys;
        &push::Signer
    };
    for n in notices {
        match push::send(signer, to, n.as_bytes()).await {
            Ok(()) => {}
            Err(PushError::Gone) => {
                let _ = lock(&inner.doors).set_push(id, None);
                inner.change();
                return;
            }
            Err(e) => tracing::warn!("device {id} was not told: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use termos_core::agents::{Asks, Key, Question};

    #[test]
    fn what_waits_is_told_once_and_names_no_secret() {
        let start = Instant::now();
        let after = Duration::from_secs(20);
        let at = |s: u64| start + Duration::from_secs(s);
        let mut told = HashSet::new();
        let mut row = Row::new(Key::fresh(), Kind::Cli, "claude", State::Asks, start);
        row.folder = Some("/home/u/shop".into());
        row.set_title("the secret plan");
        row.question = Some(Question::new(Asks::Permission, "rm -r everything"));
        let rows = [row.clone()];
        let (out, next) = due(&rows, &mut told, after, at(5));
        assert!(out.is_empty());
        assert_eq!(next, Some(at(20)));
        let (out, next) = due(&rows, &mut told, after, at(20));
        assert_eq!(next, None);
        assert_eq!(out.len(), 1);
        let v: serde_json::Value = serde_json::from_str(&out[0]).expect("json");
        assert_eq!(v["title"], "claude needs you");
        assert_eq!(v["body"], "shop");
        assert!(!out[0].contains("everything") && !out[0].contains("secret"));
        assert!(due(&rows, &mut told, after, at(90)).0.is_empty());
        // Another question is news; one that was answered is not.
        row.question = Some(Question::new(Asks::Permission, "ls"));
        assert_eq!(due(&[row.clone()], &mut told, after, at(90)).0.len(), 1);
        row.question = None;
        row.state = State::WORKING;
        assert_eq!(
            due(&[row.clone()], &mut told, after, at(99)),
            (vec![], None)
        );
        assert!(told.is_empty());
        // Done and seen needs no notice.
        row.state = State::Finished { seen: true };
        assert!(due(&[row.clone()], &mut told, after, at(99)).0.is_empty());
        row.state = State::Finished { seen: false };
        assert_eq!(due(&[row], &mut told, after, at(99)).0.len(), 1);
    }
}
