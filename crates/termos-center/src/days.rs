// SPDX-License-Identifier: GPL-3.0-or-later
//! What the agents did each day (D-139): the conversations with Claude
//! Code, Codex, Gemini CLI and TermOS's own agent, and the harness's plans,
//! by title and folder.
//!
//! They are read when asked, from the logs that are there anyway: the CLIs'
//! ([`termos_devkit::talks`]), TermOS's saved conversations and the
//! harness's audit logs. Nothing new is stored. `[center] cli-usage =
//! false` leaves the CLIs' logs alone here too.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use jiff::civil::Date;
use jiff::tz::TimeZone;
use termos_core::config::Config;
use termos_core::paths::Paths;
use termos_core::redact;
use termos_devkit::accounts::{Accounts, DEFAULT};
use termos_devkit::talks;

/// A quarter of an hour, as [`talks::Talk::active`] counts.
const SLOT: i64 = 900;

/// A conversation or a plan on one day.
#[derive(Clone, PartialEq, Eq)]
pub struct Item {
    /// "Claude Code", "TermOS's agent", "Harness".
    pub who: String,
    /// Its account, when it is not the default one.
    pub account: Option<String>,
    /// Empty when nothing says what it was about.
    pub title: String,
    pub folder: Option<PathBuf>,
    /// The first and the last quarter of an hour of that day with something
    /// in it (Unix seconds; the end is the quarter's end).
    pub from: i64,
    pub to: i64,
    /// Not talked to by a person (`claude -p`, a harness task).
    pub automatic: bool,
}

impl std::fmt::Debug for Item {
    // What was asked stays out of logs (D-017).
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Item")
            .field("who", &self.who)
            .field("folder", &self.folder)
            .finish_non_exhaustive()
    }
}

/// A day with something in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Day {
    pub date: Date,
    /// The one that ended last first.
    pub items: Vec<Item>,
}

/// What was found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Days {
    /// The latest first.
    pub days: Vec<Day>,
    /// Logs that could not be read.
    pub skipped: usize,
    /// The CLIs' logs were left alone (`[center] cli-usage = false`).
    pub without_clis: bool,
}

/// Where the logs are, and what time it is for the user.
pub struct Place<'a> {
    pub paths: &'a Paths,
    pub config: &'a Config,
    pub get: &'a dyn Fn(&str) -> Option<String>,
    pub home: Option<&'a Path>,
    pub tz: TimeZone,
}

impl std::fmt::Debug for Place<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Place")
            .field("paths", &self.paths)
            .finish_non_exhaustive()
    }
}

/// Something with the quarter hours it was active in.
struct Active {
    item: Item,
    slots: BTreeSet<i64>,
    /// Its account in each, where that changed.
    accounts: BTreeMap<i64, String>,
}

fn seconds(date: Date, tz: &TimeZone) -> Option<i64> {
    date.to_zoned(tz.clone())
        .ok()
        .map(|z| z.timestamp().as_second())
}

/// The days from `first` to `last`, both with them. Reading takes a moment:
/// not for the thread that draws.
pub fn read(at: &Place<'_>, first: Date, last: Date) -> Days {
    let (Some(since), Some(until)) = (
        seconds(first, &at.tz),
        last.tomorrow().ok().and_then(|d| seconds(d, &at.tz)),
    ) else {
        return Days::default();
    };
    let mut found = Days {
        without_clis: !at.config.center.cli_usage,
        ..Days::default()
    };
    let mut all = Vec::new();
    if at.config.center.cli_usage {
        let accounts = Accounts::load(&at.paths.data_dir).ok();
        let homes = talks::homes(accounts.as_ref(), at.get, at.home);
        let list = talks::list(&homes, since, until);
        found.skipped = list.skipped;
        all.extend(list.talks.into_iter().map(|t| Active {
            accounts: if t.accounts.len() > 1 {
                t.active
                    .iter()
                    .filter_map(|s| Some((*s, t.account_at(*s)?.to_owned())))
                    .collect()
            } else {
                BTreeMap::new()
            },
            item: Item {
                who: t.tool.title().to_owned(),
                account: t.accounts.first().filter(|a| *a != DEFAULT).cloned(),
                title: t.title,
                folder: t.folder,
                from: 0,
                to: 0,
                automatic: t.automatic,
            },
            slots: t.active,
        }));
    }
    all.extend(own(at.paths, since));
    all.extend(plans(&at.paths.state_dir, since));
    found.days = by_day(all, since, until, &at.tz);
    found
}

/// Sorts what was active into the days of `tz`.
fn by_day(all: Vec<Active>, since: i64, until: i64, tz: &TimeZone) -> Vec<Day> {
    let mut days: BTreeMap<Date, Vec<Item>> = BTreeMap::new();
    for a in all {
        let mut on: BTreeMap<Date, (i64, i64)> = BTreeMap::new();
        for slot in a.slots {
            let t = slot * SLOT;
            // A quarter can begin before the range, where a day does not
            // start on one.
            if t + SLOT <= since || t >= until {
                continue;
            }
            let Ok(stamp) = jiff::Timestamp::from_second(t.max(since)) else {
                continue;
            };
            let e = on
                .entry(stamp.to_zoned(tz.clone()).date())
                .or_insert((t, t + SLOT));
            e.1 = t + SLOT;
        }
        for (date, (from, to)) in on {
            // The one it ended that day under.
            let account = match a.accounts.get(&(to / SLOT - 1)) {
                Some(name) => Some(name.clone()).filter(|n| n != DEFAULT),
                None => a.item.account.clone(),
            };
            days.entry(date).or_default().push(Item {
                from,
                to,
                account,
                ..a.item.clone()
            });
        }
    }
    days.into_iter()
        .rev()
        .map(|(date, mut items)| {
            items.sort_by(|a, b| {
                (b.to, b.from, &a.who, &a.title).cmp(&(a.to, a.from, &b.who, &b.title))
            });
            Day { date, items }
        })
        .collect()
}

/// Whether a file may have something from `since` on.
fn recent(path: &Path, since: i64) -> bool {
    let changed = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|d| i64::try_from(d.as_secs()).ok());
    changed.is_none_or(|t| t >= since)
}

fn slot_of(time: &str) -> Option<i64> {
    let t: jiff::Timestamp = time.parse().ok()?;
    Some(t.as_second().div_euclid(SLOT))
}

/// The conversations with TermOS's agent, those saved. When they were at it
/// is in the history journal (each reply's tokens, each tool call) and,
/// beyond the days that keeps, in their audit logs (tool calls only).
/// Opening a window and closing it again is not being at it.
fn own(paths: &Paths, since: i64) -> Vec<Active> {
    use termos_ai::{audit, history};
    use termos_core::journal::{Event, Journal};
    let dir = history::dir(&paths.state_dir);
    let logs = audit::dir(&paths.state_dir);
    let mut said: HashMap<String, BTreeSet<i64>> = HashMap::new();
    for r in Journal::new(&paths.state_dir, 1).read(since) {
        if let Event::Usage { session, .. } | Event::Tool { session, .. } = r.event {
            said.entry(session)
                .or_default()
                .insert(r.time.div_euclid(SLOT));
        }
    }
    let mut out = Vec::new();
    for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        let path = e.path();
        let Some(id) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if path.extension().is_none_or(|x| x != "json") || !recent(&path, since) {
            continue;
        }
        let Ok(s) = history::Saved::load(&dir, id) else {
            continue;
        };
        let words = s.first_words();
        if words.is_empty() {
            continue;
        }
        let mut slots = said.remove(id).unwrap_or_default();
        let steps = audit::read(&logs.join(format!("{id}.jsonl"))).unwrap_or_default();
        let tools = steps
            .iter()
            .filter(|e| matches!(e.event, audit::Event::Tool { .. }))
            .map(|e| &e.time);
        slots.extend(tools.filter_map(|t| slot_of(t)));
        if slots.is_empty() {
            // The best there is. (Saved by an older TermOS, it is when the
            // window was opened.)
            slots.extend(slot_of(&s.created));
        }
        slots.extend(slot_of(&s.updated));
        out.push(Active {
            accounts: BTreeMap::new(),
            slots,
            item: Item {
                who: "TermOS's agent".to_owned(),
                account: None,
                title: redact::title(&words),
                folder: Some(s.workspace),
                from: 0,
                to: 0,
                automatic: s.headless,
            },
        });
    }
    out
}

/// The harness's plans and best-of-N runs, from their audit logs.
fn plans(state_dir: &Path, since: i64) -> Vec<Active> {
    use termos_ai::audit::{self, Event};
    let mut out = Vec::new();
    for path in audit::list(&audit::dir(state_dir)) {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        if !name.starts_with("harness-") || !recent(&path, since) {
            continue;
        }
        let entries = audit::read(&path).unwrap_or_default();
        let folder = entries.iter().find_map(|e| match &e.event {
            Event::Session { workspace, .. } => Some(PathBuf::from(workspace)),
            _ => None,
        });
        let title = entries.iter().find_map(|e| match &e.event {
            Event::Note { text } => plan_title(text),
            _ => None,
        });
        out.push(Active {
            accounts: BTreeMap::new(),
            slots: entries.iter().filter_map(|e| slot_of(&e.time)).collect(),
            item: Item {
                who: "Harness".to_owned(),
                account: None,
                title: redact::title(title.unwrap_or("a plan from a file")),
                folder,
                from: 0,
                to: 0,
                automatic: false,
            },
        });
    }
    out
}

/// The goal in a note of the harness's log.
fn plan_title(note: &str) -> Option<&str> {
    let best = || {
        let (n, prompt) = note.strip_prefix("best of ")?.split_once(": ")?;
        n.parse::<u32>().ok().map(|_| prompt)
    };
    note.strip_prefix("goal: ").or_else(best)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use termos_ai::audit::{AuditLog, Entry, Event};

    fn paths(dir: &Path) -> Paths {
        Paths {
            config_dir: dir.join("config"),
            state_dir: dir.join("state"),
            runtime_dir: dir.join("run"),
            data_dir: dir.join("data"),
        }
    }

    fn write(file: &Path, text: &str) {
        std::fs::create_dir_all(file.parent().expect("a folder")).expect("mkdir");
        std::fs::write(file, text).expect("write");
    }

    /// Logs of three kinds over two days, as their programs write them.
    fn logs(dir: &Path) -> Paths {
        let p = paths(dir);
        let row = |t: &str, text: &str| {
            format!(
                "{}\n",
                serde_json::json!({"type": "user", "timestamp": t, "cwd": "/w/api",
                    "message": {"role": "user", "content": text}})
            )
        };
        write(
            &dir.join("home/.claude/projects/-w-api/0b8f6f0a-1111-4222-8333-444455556666.jsonl"),
            &(row("2026-12-24T21:50:00Z", "Fix the login")
                + &row("2026-12-24T23:20:00Z", "And the tests")),
        );
        termos_ai::history::Saved {
            version: 1,
            id: "20261224-100000-abcdef".into(),
            profile: "default".into(),
            provider: "p".into(),
            model: "fixture-model".into(),
            workspace: "/w/docs".into(),
            created: "2026-12-24T10:00:00Z".into(),
            updated: "2026-12-24T10:20:00Z".into(),
            messages: vec![termos_ai::provider::Message::user_text(
                "Explain the parser",
            )],
            usage: termos_ai::provider::Usage::default(),
            audit_head: None,
            headless: false,
        }
        .save(&termos_ai::history::dir(&p.state_dir))
        .expect("saved");
        let audit = termos_ai::audit::dir(&p.state_dir);
        let mut log = AuditLog::open(&audit, "harness-p1").expect("a log");
        let session = Event::Session {
            profile: "harness".into(),
            provider: "harness".into(),
            model: String::new(),
            workspace: "/w/api".into(),
            sandbox: String::new(),
        };
        log.append(session).expect("append");
        log.append(Event::Note {
            text: "goal: Add retries".into(),
        })
        .expect("append");
        // At the times of the test.
        let file = log.path().to_owned();
        let at = ["2026-12-23T09:00:00Z", "2026-12-23T09:31:00Z"];
        let lines: Vec<String> = termos_ai::audit::read(&file)
            .expect("read")
            .into_iter()
            .zip(at)
            .map(|(e, time)| {
                let e = Entry {
                    time: time.into(),
                    ..e
                };
                serde_json::to_string(&e).expect("json")
            })
            .collect();
        write(&file, &(lines.join("\n") + "\n"));
        p
    }

    fn day(s: &str) -> Date {
        s.parse().expect("a date")
    }

    fn look(dir: &Path, p: &Paths, config: &Config, tz: TimeZone, first: &str, last: &str) -> Days {
        let home = dir.join("home");
        let at = Place {
            paths: p,
            config,
            get: &|_| None,
            home: Some(&home),
            tz,
        };
        read(&at, day(first), day(last))
    }

    fn lines(d: &Days, tz: &TimeZone) -> Vec<String> {
        let clock = |t: i64| {
            let t = jiff::Timestamp::from_second(t).expect("a time");
            t.to_zoned(tz.clone()).strftime("%H:%M").to_string()
        };
        d.days
            .iter()
            .flat_map(|d| {
                d.items.iter().map(move |i| {
                    let folder = i.folder.as_deref().unwrap_or(Path::new("-"));
                    let folder = folder.display();
                    let (from, to) = (clock(i.from), clock(i.to));
                    format!("{} {from}-{to} {}: {} ({folder})", d.date, i.who, i.title)
                })
            })
            .collect()
    }

    #[test]
    fn every_agent_is_listed_by_day() {
        let dir = tempfile::tempdir().expect("tempdir");
        let p = logs(dir.path());
        let config = Config::default();
        let utc = TimeZone::UTC;
        let d = look(
            dir.path(),
            &p,
            &config,
            utc.clone(),
            "2026-12-23",
            "2026-12-25",
        );
        assert_eq!(
            lines(&d, &utc),
            [
                "2026-12-24 21:45-23:30 Claude Code: Fix the login (/w/api)",
                "2026-12-24 10:00-10:30 TermOS's agent: Explain the parser (/w/docs)",
                "2026-12-23 09:00-09:45 Harness: Add retries (/w/api)",
            ]
        );
        // One day only.
        let d = look(
            dir.path(),
            &p,
            &config,
            utc.clone(),
            "2026-12-23",
            "2026-12-23",
        );
        assert_eq!(d.days.len(), 1);
        assert_eq!(lines(&d, &utc).len(), 1, "{:?}", lines(&d, &utc));
        // What was begun before and touched since is not on a day on which
        // nothing was done.
        let d = look(
            dir.path(),
            &p,
            &config,
            utc.clone(),
            "2026-12-25",
            "2026-12-26",
        );
        assert_eq!(lines(&d, &utc), Vec::<String>::new());
        // The user's own days: past midnight it is another one.
        let tz = TimeZone::fixed(jiff::tz::offset(1));
        let d = look(
            dir.path(),
            &p,
            &config,
            tz.clone(),
            "2026-12-24",
            "2026-12-25",
        );
        assert_eq!(
            lines(&d, &tz)[..2],
            [
                "2026-12-25 00:15-00:30 Claude Code: Fix the login (/w/api)",
                "2026-12-24 22:45-23:00 Claude Code: Fix the login (/w/api)",
            ]
        );
        // The CLIs' logs are not touched when the user said so.
        let mut config = Config::default();
        config.center.cli_usage = false;
        let d = look(dir.path(), &p, &config, utc, "2026-12-23", "2026-12-25");
        assert!(d.without_clis);
        assert_eq!(d.days.iter().map(|d| d.items.len()).sum::<usize>(), 2);
        // Nothing was written, and what was asked is in no log.
        assert!(!format!("{d:?}").contains("Explain"));
    }

    /// Continued under another account today, it was the first one's
    /// yesterday.
    #[test]
    fn a_day_has_the_account_of_that_day() {
        let dir = tempfile::tempdir().expect("tempdir");
        let p = logs(dir.path());
        let id = "0b8f6f0a-1111-4222-8333-444455556666";
        let first = std::fs::read_to_string(
            dir.path()
                .join(format!("home/.claude/projects/-w-api/{id}.jsonl")),
        )
        .expect("the log");
        write(
            &p.data_dir.join("accounts/accounts.toml"),
            "[accounts.claude.work]\n",
        );
        let more = first
            .lines()
            .next()
            .expect("a row")
            .replace("24T21:50", "25T09:00");
        write(
            &p.data_dir
                .join(format!("accounts/claude/work/projects/-w-api/{id}.jsonl")),
            &format!("{first}{more}\n"),
        );
        let utc = TimeZone::UTC;
        let d = look(
            dir.path(),
            &p,
            &Config::default(),
            utc,
            "2026-12-24",
            "2026-12-25",
        );
        let got: Vec<_> = d
            .days
            .iter()
            .map(|d| (d.date.day(), d.items[0].account.as_deref()))
            .collect();
        assert_eq!(got, [(25, Some("work")), (24, None)]);
    }

    /// A day on which TermOS's agent only answered is one it worked on;
    /// one on which its window was opened and closed is not.
    #[test]
    fn the_agents_days_are_those_it_said_something() {
        use termos_core::journal::{Event, Journal, Record};
        let dir = tempfile::tempdir().expect("tempdir");
        let p = logs(dir.path());
        let id = "20261224-100000-abcdef";
        let at = |t: &str| t.parse::<jiff::Timestamp>().expect("a time").as_second();
        let journal = Journal::new(&p.state_dir, 365);
        let add = |time: &str, event| {
            let time = at(time);
            journal.append(&Record { time, event }).expect("append");
        };
        add(
            "2026-12-25T08:00:00Z",
            Event::Usage {
                session: id.into(),
                provider: "p".into(),
                model: "fixture-model".into(),
                input: 1,
                output: 1,
                cache_read: 0,
                cache_write: 0,
                cost: None,
            },
        );
        for state in ["started", "ended"] {
            add(
                "2026-12-26T08:00:00Z",
                Event::Session {
                    session: id.into(),
                    profile: "default".into(),
                    provider: "p".into(),
                    model: "fixture-model".into(),
                    state: state.into(),
                },
            );
        }
        let utc = TimeZone::UTC;
        let d = look(
            dir.path(),
            &p,
            &Config::default(),
            utc.clone(),
            "2026-12-25",
            "2026-12-26",
        );
        assert_eq!(
            lines(&d, &utc),
            ["2026-12-25 08:00-08:15 TermOS's agent: Explain the parser (/w/docs)"]
        );
    }

    #[test]
    fn plans_are_named_after_their_goal() {
        assert_eq!(plan_title("goal: Add retries"), Some("Add retries"));
        assert_eq!(plan_title("best of 3: Add: retries"), Some("Add: retries"));
        for other in ["run: t1 coding", "best of all: x", "t1: goal: x"] {
            assert_eq!(plan_title(other), None, "{other}");
        }
    }
}
