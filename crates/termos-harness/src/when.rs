// SPDX-License-Identifier: GPL-3.0-or-later
//! When a plan starts, as a user writes it: nothing (its turn), `22:30`,
//! `in 2h`, `tomorrow 9:00`, `mon 9:00`, `2027-01-04 09:00`, `after PLAN`.

use jiff::civil::{Date, Time, Weekday};
use jiff::tz::TimeZone;
use jiff::{Timestamp, ToSpan as _, ZonedDateTime};

use crate::kept::{Start, is_id};

/// What there is to write, for who wrote something else.
pub const HOW: &str = "a time is 22:30, `in 2h`, `tomorrow 9:00`, `mon 9:00` or 2027-01-04 09:00";

/// The most days ahead.
const MOST_DAYS: i64 = 366;

/// Reads `text`, as of `now`.
pub fn parse(text: &str, now: &ZonedDateTime) -> Result<Start, String> {
    let text = text.trim().to_lowercase();
    if text.is_empty() {
        return Ok(Start::Turn);
    }
    if let Some(id) = text.strip_prefix("after ") {
        let id = id.trim();
        return match is_id(id) {
            true => Ok(Start::After(id.to_owned())),
            false => Err(format!("`{id}` is no plan")),
        };
    }
    let how = || HOW.to_owned();
    let at = match text.strip_prefix("in ") {
        Some(rest) => {
            let seconds = seconds(rest).ok_or_else(how)?;
            now.timestamp().as_second().checked_add(seconds)
        }
        None => date(&text, now).map(|z| z.timestamp().as_second()),
    };
    let at = at.ok_or_else(how)?;
    if at > now.timestamp().as_second() + MOST_DAYS * 24 * 3600 {
        return Err("that is more than a year away".into());
    }
    if at < now.timestamp().as_second() {
        return Err("that has passed".into());
    }
    Ok(Start::At(at))
}

/// `2h`, `1h30m`, `90 min`, `2 days`
fn seconds(text: &str) -> Option<i64> {
    let mut rest = text.trim();
    let mut all: i64 = 0;
    while !rest.is_empty() {
        let digits = rest.find(|c: char| !c.is_ascii_digit())?;
        let n: i64 = rest[..digits].parse().ok()?;
        rest = rest[digits..].trim_start();
        let end = rest
            .find(|c: char| !c.is_ascii_alphabetic())
            .unwrap_or(rest.len());
        let unit = match &rest[..end] {
            "m" | "min" | "mins" | "minute" | "minutes" => 60,
            "h" | "hour" | "hours" => 3600,
            "d" | "day" | "days" => 24 * 3600,
            _ => return None,
        };
        rest = rest[end..].trim_start();
        all = all.checked_add(n.checked_mul(unit)?)?;
    }
    (all > 0).then_some(all)
}

fn time(text: &str) -> Option<Time> {
    let (h, m) = text.split_once(':')?;
    let two = |s: &str| (1..=2).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit());
    if !two(h) || m.len() != 2 || !two(m) {
        return None;
    }
    Time::new(h.parse().ok()?, m.parse().ok()?, 0, 0).ok()
}

fn weekday(text: &str) -> Option<Weekday> {
    const ALL: [(&str, Weekday); 7] = [
        ("monday", Weekday::Monday),
        ("tuesday", Weekday::Tuesday),
        ("wednesday", Weekday::Wednesday),
        ("thursday", Weekday::Thursday),
        ("friday", Weekday::Friday),
        ("saturday", Weekday::Saturday),
        ("sunday", Weekday::Sunday),
    ];
    let mut found = ALL.iter().filter(|(n, _)| n.starts_with(text));
    let one = found.next().filter(|_| text.len() >= 3)?;
    Some(one.1)
}

fn date(text: &str, now: &ZonedDateTime) -> Option<ZonedDateTime> {
    let on = |d: Date, t: Time| {
        d.to_datetime(t)
            .to_zoned_datetime(now.time_zone().clone())
            .ok()
    };
    let today = now.date();
    let Some((day, clock)) = text.rsplit_once(' ') else {
        // Today, or tomorrow when that has passed.
        let t = time(text)?;
        let first = on(today, t)?;
        return match first > *now {
            true => Some(first),
            false => on(today.checked_add(1.day()).ok()?, t),
        };
    };
    let (day, t) = (day.trim(), time(clock)?);
    if let Some(w) = weekday(day) {
        let mut d = today;
        for _ in 0..8 {
            let z = on(d, t)?;
            if d.weekday() == w && z > *now {
                return Some(z);
            }
            d = d.checked_add(1.day()).ok()?;
        }
        return None;
    }
    let d = match day {
        "today" => today,
        "tomorrow" => today.checked_add(1.day()).ok()?,
        _ => day.parse().ok()?,
    };
    on(d, t)
}

/// `at` as a person says it: `22:30`, `Mon 09:00`, `2027-01-04 09:00`.
pub fn at(at: i64) -> String {
    say(at, &ZonedDateTime::now())
}

fn say(at: i64, now: &ZonedDateTime) -> String {
    let Ok(at) = Timestamp::from_second(at) else {
        return "?".into();
    };
    let at = at.to_zoned_datetime(now.time_zone().clone());
    let format = match at.date().since(now.date()).map(|s| s.get_days()) {
        Ok(0) => "%H:%M",
        Ok(1..=6) => "%a %H:%M",
        _ => "%Y-%m-%d %H:%M",
    };
    at.strftime(format).to_string()
}

/// [`parse`] on this computer, now.
pub fn read(text: &str) -> Result<Start, String> {
    parse(
        text,
        &Timestamp::now().to_zoned_datetime(TimeZone::system()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Thursday.
    fn now() -> ZonedDateTime {
        "2026-12-31T22:00:00+01:00[Europe/Berlin]"
            .parse()
            .expect("a time")
    }

    #[test]
    fn times_as_a_user_writes_them() {
        for (text, wanted) in [
            ("22:30", "22:30"),
            ("9:00", "Fri 09:00"),
            ("22:00", "Fri 22:00"),
            ("today 23:59", "23:59"),
            ("in 1h30m", "23:30"),
            ("in 90 min", "23:30"),
            ("in 2 days", "Sat 22:00"),
            ("Tomorrow 9:00", "Fri 09:00"),
            ("mon 9:00", "Mon 09:00"),
            ("thursday 9:00", "2027-01-07 09:00"),
            ("thu 23:00", "23:00"),
            ("2027-02-03  07:15", "2027-02-03 07:15"),
        ] {
            let Ok(Start::At(at)) = parse(text, &now()) else {
                panic!("{text}: {:?}", parse(text, &now()));
            };
            assert_eq!(say(at, &now()), wanted, "{text}");
        }
        assert_eq!(parse("  ", &now()), Ok(Start::Turn));
        let after = parse("after 20261231-a1", &now());
        assert_eq!(after, Ok(Start::After("20261231-a1".into())));
    }

    #[test]
    fn what_is_no_time() {
        for text in [
            "soon",
            "25:00",
            "9",
            "9:5",
            "in",
            "in 2",
            "in 0h",
            "in 2 weeks",
            "mo 9:00",
            "today 9:00",
            "2026-01-01 09:00",
            "2029-01-01 09:00",
            "after ../x",
            "after",
            "in 99999999999999999999h",
            "in 9223372036854775807h",
            ":",
            "+1:00",
            "é",
        ] {
            assert!(parse(text, &now()).is_err(), "{text}");
        }
    }
}
