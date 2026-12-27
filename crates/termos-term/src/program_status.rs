// SPDX-License-Identifier: GPL-3.0-or-later
//! What a program says it is doing: the Program Status Protocol (OSC 7501),
//! as coding agents, build tools and `tos status` send it.
//!
//! ```text
//! ESC ] 7501 ; state=blocked:kind=permission:app=codex:msg=<base64> ESC \
//! ```
//!
//! - A report is the whole of what is known under its `id`; one without an
//!   `id` is of the program itself. `state=clear` takes back.
//! - Anything too long, a bad `id` and bad text drop the whole report, as in
//!   the other terminals; keys and values nobody knows are left out.
//! - `7501;?` asks whether this is read. The answer ([`answer`]) is always
//!   the same: nothing a program said is ever sent back to it. Only who shows
//!   the reports gives it.
//!
//! [`parse`] reads the body of one sequence, [`Records`] keeps what a pane's
//! programs said, and [`Message::sequence`] writes one. What it says is a
//! claim of the program: it is shown, and nothing is allowed because of it.

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
pub use termos_core::status::{Kind, State};

/// The number of the OSC.
pub const NUMBER: u16 = 7501;
/// Longest body read: the whole sequence has at most 4096 bytes.
pub const MAX_BODY: usize = 4087;
/// Records kept for a pane.
pub const MAX_RECORDS: usize = 64;
/// Longest title and message, in bytes of UTF-8.
pub const MAX_TITLE: usize = 192;
pub const MAX_MSG: usize = 2048;

const MAX_KEY: usize = 16;
const MAX_NAME: usize = 32;
const MAX_NAMES: usize = 8;
const MAX_ID: usize = 128;

/// Asks a terminal whether it reads reports.
pub const QUERY: &str = "\x1b]7501;?\x1b\\";

/// The answer to [`QUERY`], which ends as the question did.
pub fn answer(bel: bool) -> String {
    let words = |all: &[&str]| all.join(",");
    format!(
        "\x1b]7501;?:states={}:kinds={}{}",
        words(&State::ALL.map(State::word)),
        words(&Kind::ALL.map(Kind::word)),
        if bel { "\x07" } else { "\x1b\\" }
    )
}

/// Which part of a program's work a report is about: names joined by `/`.
#[derive(Clone, PartialEq, Eq)]
pub struct Id(String);

fn is_name(s: &str) -> bool {
    (1..=MAX_NAME).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.+-".contains(&b))
}

impl Id {
    /// Of a question that a `termos` command asks. It has a name of its own: a
    /// program without one, a build in the background perhaps, speaks for the
    /// whole pane, and would take the question back.
    pub fn of_a_question() -> Self {
        Self("termos-asks".to_owned())
    }

    /// `None`: it is none. Such a report must not count for the program
    /// itself: `state=clear:id=a@b` would take back everything.
    pub fn parse(s: &str) -> Option<Self> {
        let fine =
            s.len() <= MAX_ID && s.split('/').count() <= MAX_NAMES && s.split('/').all(is_name);
        fine.then(|| Self(s.to_owned()))
    }

    /// Whether `other` is this one or a part of it.
    fn covers(&self, other: &Id) -> bool {
        other
            .0
            .strip_prefix(&self.0)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    }
}

/// What a program said of itself, or of a part of its work.
#[derive(Clone, PartialEq, Eq)]
pub struct Record {
    pub state: State,
    /// What a blocked one waits for.
    pub kind: Option<Kind>,
    /// In percent, of one that works or is blocked.
    pub progress: Option<u8>,
    /// Which program it says it is.
    pub app: Option<String>,
    pub title: Option<String>,
    pub msg: Option<String>,
}

impl Record {
    pub fn new(state: State) -> Self {
        Self {
            state,
            kind: None,
            progress: None,
            app: None,
            title: None,
            msg: None,
        }
    }
}

/// One sequence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    /// Is this read here?
    Query,
    /// `None`: the program itself.
    Set(Option<Id>, Record),
    /// Take back this part and those below it, or (`None`) everything.
    Clear(Option<Id>),
}

// What programs say can quote anything: not in logs.
impl std::fmt::Debug for Id {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Id(..)")
    }
}

impl std::fmt::Debug for Record {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Record")
            .field("state", &self.state)
            .field("kind", &self.kind)
            .field("progress", &self.progress)
            .finish_non_exhaustive()
    }
}

/// Characters that hide a part of a text or turn it round. Persian and Indic
/// texts need the two joiners.
fn hides(c: char) -> bool {
    termos_core::redact::unseen(c) && !matches!(c, '\u{200c}' | '\u{200d}')
}

/// `text` as it can be sent: on one line, without what is not shown, and at
/// most `most` bytes long.
pub fn plain(text: &str, most: usize) -> String {
    let mut out = String::new();
    for c in text.chars() {
        let c = if c.is_control() { ' ' } else { c };
        if hides(c) {
            continue;
        }
        if out.len() + c.len_utf8() > most {
            break;
        }
        out.push(c);
    }
    out.trim().to_owned()
}

/// The text in a `title` or `msg`: an outer `None` drops the report, an inner
/// one is no text.
fn text(encoded: &[u8], most: usize) -> Option<Option<String>> {
    // Padding can be left out, but not a part of it.
    let engine = if encoded.contains(&b'=') {
        STANDARD
    } else {
        STANDARD_NO_PAD
    };
    let bytes = engine.decode(encoded).ok().filter(|b| b.len() <= most)?;
    let text = String::from_utf8(bytes).ok()?;
    if text.chars().any(char::is_control) {
        return None;
    }
    let text: String = text.chars().filter(|c| !hides(*c)).collect();
    Some(Some(text).filter(|t| !t.is_empty()))
}

fn percent(value: &[u8]) -> Option<u8> {
    let digits = !value.is_empty() && value.iter().all(u8::is_ascii_digit);
    let value = std::str::from_utf8(value).ok().filter(|_| digits)?;
    value.parse::<u8>().ok().filter(|p| *p <= 100)
}

/// Reads what follows `7501;`. `None`: it is nothing, or not to be trusted.
pub fn parse(body: &[u8]) -> Option<Message> {
    if body.len() > MAX_BODY {
        return None;
    }
    // Only this: an answer to a query of ours begins with it, too, and two
    // terminals would answer each other.
    if body.trim_ascii() == b"?" {
        return Some(Message::Query);
    }
    let (mut state, mut id, mut kind, mut progress) = (None, None, None, None);
    let (mut app, mut title, mut msg) = (None, None, None);
    for pair in body.split(|b| *b == b':') {
        let Some(at) = pair.iter().position(|b| *b == b'=') else {
            continue;
        };
        let (key, value) = (pair[..at].trim_ascii(), pair[at + 1..].trim_ascii());
        if key.len() > MAX_KEY {
            return None;
        }
        // Broken limits drop the report before anything is left out, also
        // where a later pair replaces the value.
        match key {
            b"app" if value.len() > MAX_NAME => return None,
            b"title" if value.len() > MAX_TITLE.div_ceil(3) * 4 => return None,
            b"msg" if value.len() > MAX_MSG.div_ceil(3) * 4 => return None,
            b"id" => {
                id = Some(Id::parse(std::str::from_utf8(value).ok()?)?);
                continue;
            }
            _ => {}
        }
        let known = |b: &u8| b.is_ascii_alphanumeric() || b"_.,+/=-".contains(b);
        if !value.iter().all(known) {
            continue;
        }
        match key {
            b"state" => state = Some(value),
            b"kind" => kind = Some(value),
            b"progress" => progress = Some(value),
            b"app" => app = Some(value),
            b"title" => title = Some(value),
            b"msg" => msg = Some(value),
            _ => {}
        }
    }
    let state = state?;
    let title = title.map_or(Some(None), |t| text(t, MAX_TITLE))?;
    let msg = msg.map_or(Some(None), |t| text(t, MAX_MSG))?;
    if state == b"clear" {
        return Some(Message::Clear(id));
    }
    let state = State::ALL
        .into_iter()
        .find(|s| s.word().as_bytes() == state)?;
    let blocked = state == State::Blocked;
    let kind = kind.filter(|_| blocked).and_then(|k| {
        let mut all = Kind::ALL.into_iter();
        all.find(|x| x.word().as_bytes() == k)
    });
    let progress = progress
        .filter(|_| blocked || state == State::Working)
        .and_then(percent);
    let app = app
        .and_then(|a| std::str::from_utf8(a).ok())
        .filter(|a| is_name(a))
        .map(str::to_owned);
    let record = Record {
        state,
        kind,
        progress,
        app,
        title,
        msg,
    };
    Some(Message::Set(id, record))
}

impl Message {
    /// The bytes that say this, for a terminal.
    pub fn sequence(&self) -> String {
        let (id, record) = match self {
            Message::Query => return QUERY.to_owned(),
            Message::Clear(id) => (id, None),
            Message::Set(id, r) => (id, Some(r)),
        };
        let mut out = format!(
            "\x1b]7501;state={}",
            record.map_or("clear", |r| r.state.word())
        );
        let mut pair = |key: &str, value: &str| {
            out.push(':');
            out.push_str(key);
            out.push('=');
            out.push_str(value);
        };
        if let Some(app) = record.and_then(|r| r.app.as_ref()) {
            pair("app", app);
        }
        if let Some(id) = id {
            pair("id", &id.0);
        }
        if let Some(r) = record {
            if let Some(k) = r.kind {
                pair("kind", k.word());
            }
            if let Some(p) = r.progress {
                pair("progress", &p.to_string());
            }
            if let Some(t) = &r.title {
                pair("title", &STANDARD.encode(t));
            }
            if let Some(m) = &r.msg {
                pair("msg", &STANDARD.encode(m));
            }
        }
        out.push_str("\x1b\\");
        out
    }
}

/// What the programs in one pane said, and did not take back.
#[derive(Debug, Default)]
pub struct Records(Vec<Kept>);

#[derive(Debug)]
struct Kept {
    /// `None`: of the program itself.
    id: Option<Id>,
    record: Record,
    /// It was shown in this state ([`Records::is_news`]).
    shown: bool,
}

impl Records {
    /// Takes a report in, the newest last.
    pub fn apply(&mut self, message: Message) {
        match message {
            Message::Query => {}
            Message::Clear(None) => self.0.clear(),
            Message::Clear(Some(id)) => self
                .0
                .retain(|k| k.id.as_ref().is_none_or(|i| !id.covers(i))),
            Message::Set(id, record) => {
                let old = self.0.iter().position(|k| k.id == id);
                let old = old.map(|at| self.0.remove(at));
                if self.0.len() == MAX_RECORDS {
                    self.0.remove(0);
                }
                let shown = old.is_some_and(|k| k.shown && k.record.state == record.state);
                self.0.push(Kept { id, record, shown });
            }
        }
    }

    /// Whether something is asked under another id than `id`.
    pub fn asks_besides(&self, id: &Id) -> bool {
        self.0
            .iter()
            .any(|k| k.record.state == State::Blocked && k.id.as_ref() != Some(id))
    }

    /// The program that said it is no longer there: a shell shows its prompt.
    /// Only how its work ended still stands.
    pub fn ended(&mut self) {
        self.0
            .retain(|k| matches!(k.record.state, State::Done | State::Error));
    }

    /// The user has seen that parts of the work failed. Whether there were
    /// any: what the program says of itself counts again then.
    pub fn failures_seen(&mut self) -> bool {
        let all = self.0.len();
        self.0
            .retain(|k| k.id.is_none() || k.record.state != State::Error);
        self.0.len() < all
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Which of them stands for all. That is the word of the program itself.
    /// A part of its work counts only when it waits for the user or failed,
    /// and more urgently: a dev server that an agent started works for as long
    /// as it lives. The newest of several.
    fn first(&self) -> Option<usize> {
        let urgency = |k: &Kept| match k.record.state {
            State::Blocked => 2,
            State::Error => 1,
            _ => 0,
        };
        let own = self.0.iter().position(|k| k.id.is_none());
        let parts = self.0.iter().enumerate();
        let part = parts
            .filter(|(_, k)| k.id.is_some() && urgency(k) > 0)
            .max_by_key(|(_, k)| urgency(k));
        match (own, part) {
            (Some(o), Some((_, p))) if urgency(p) <= urgency(&self.0[o]) => Some(o),
            (_, Some((at, _))) => Some(at),
            (own, None) => own,
        }
    }

    /// The state of [`Records::sum`].
    pub fn state(&self) -> Option<State> {
        self.first().map(|at| self.0[at].record.state)
    }

    /// What all of it comes to.
    pub fn sum(&self) -> Option<Record> {
        let first = &self.0[self.first()?];
        let mut record = first.record.clone();
        if record.app.is_none() {
            record.app = first.id.as_ref().and_then(|id| self.app_above(id));
        }
        Some(record)
    }

    /// Whether [`Records::sum`] says something that it has not said before,
    /// and not only what still stands now that a part of the work goes on.
    /// Asking takes it as said.
    pub fn is_news(&mut self) -> bool {
        let first = self.first();
        first.is_some_and(|at| !std::mem::replace(&mut self.0[at].shown, true))
    }

    /// The program a part belongs to: said by the nearest above it.
    fn app_above(&self, id: &Id) -> Option<String> {
        let app_of = |id: Option<&str>| {
            let mut all = self.0.iter();
            let said = all.find(|k| k.id.as_ref().map(|i| i.0.as_str()) == id)?;
            said.record.app.clone()
        };
        let mut above = id.0.as_str();
        while let Some((up, _)) = above.rsplit_once('/') {
            above = up;
            if let Some(app) = app_of(Some(above)) {
                return Some(app);
            }
        }
        app_of(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(s: &str) -> Id {
        Id::parse(s).expect("an id")
    }

    fn set(body: &str) -> Option<Record> {
        match parse(body.as_bytes()) {
            Some(Message::Set(_, r)) => Some(r),
            _ => None,
        }
    }

    fn state(body: &str) -> Option<State> {
        set(body).map(|r| r.state)
    }

    /// The bodies other terminals test their parsers with, and what comes of
    /// them there.
    #[test]
    fn reports_as_other_terminals_read_them() {
        let all = "state=blocked:kind=permission:progress=42:id=tf/plan:app=terraform:\
                   title=UGxhbg==:msg=QXBwbHkgMyB0byBhZGQsIDEgdG8gY2hhbmdlLCAwIHRvIGRlc3Ryb3k/";
        assert_eq!(
            parse(all.as_bytes()),
            Some(Message::Set(
                Some(id("tf/plan")),
                Record {
                    state: State::Blocked,
                    kind: Some(Kind::Permission),
                    progress: Some(42),
                    app: Some("terraform".into()),
                    title: Some("Plan".into()),
                    msg: Some("Apply 3 to add, 1 to change, 0 to destroy?".into()),
                }
            ))
        );
        for s in State::ALL {
            let r = set(&format!("state={}", s.word())).expect("a report");
            assert_eq!(r, Record::new(s));
        }
        let r = set(" state = working :\tapp=cargo\t").expect("a report");
        assert_eq!((r.state, r.app.as_deref()), (State::Working, Some("cargo")));
        // The last of several counts; what nobody knows is left out.
        let r = set("state=idle:app=a:state=done:app=b").expect("a report");
        assert_eq!((r.state, r.app.as_deref()), (State::Done, Some("b")));
        let odd = "garbage:=x:Bad=1:app=b@d:future=yes:state=working:app=ok:::";
        assert_eq!(set(odd).and_then(|r| r.app).as_deref(), Some("ok"));
        for body in ["", "app=cargo", "state=sleeping", "state=", "state=IDLE"] {
            assert_eq!(parse(body.as_bytes()), None, "{body}");
        }
        // kitty's own.
        assert_eq!(parse(b"process-exited:status=256:token=ab12"), None);
    }

    #[test]
    fn a_kind_and_progress_only_where_they_mean_something() {
        let of = |body: &str| set(body).map(|r| (r.kind, r.progress));
        assert_eq!(
            of("state=working:kind=auth:progress=10"),
            Some((None, Some(10)))
        );
        assert_eq!(of("state=done:kind=auth:progress=10"), Some((None, None)));
        assert_eq!(of("state=blocked:kind=dance"), Some((None, None)));
        assert_eq!(
            of("state=blocked:kind=auth"),
            Some((Some(Kind::Auth), None))
        );
        for (value, progress) in [
            ("0", Some(0)),
            ("100", Some(100)),
            ("007", Some(7)),
            ("101", None),
            ("256", None),
            ("99999999999999999999", None),
            ("-1", None),
            ("+1", None),
            ("4.5", None),
            ("1_0", None),
            ("", None),
        ] {
            let body = format!("state=working:progress={value}");
            assert_eq!(set(&body).map(|r| r.progress), Some(progress), "{value}");
        }
    }

    #[test]
    fn a_bad_id_never_stands_for_the_program_itself() {
        let long = "a".repeat(32);
        for good in [
            "a",
            "build/test",
            "A-Z_0.9+",
            &long,
            "a/b/c/d/e/f/g/h",
            &[long.as_str(); 3].join("/"),
        ] {
            let body = format!("state=clear:id={good}");
            assert_eq!(parse(body.as_bytes()), Some(Message::Clear(Some(id(good)))));
        }
        for bad in [
            "",
            "/",
            "a/",
            "/a",
            "a//b",
            "a,b",
            "a=b",
            "a@b",
            "a b",
            "a%20b",
            &"a".repeat(33),
            "a/b/c/d/e/f/g/h/i",
            &format!("{}/b", [long.as_str(); 4].join("/")),
        ] {
            for body in [
                format!("state=clear:id={bad}"),
                format!("state=clear:id={bad}:id=a"),
                format!("state=idle:id=a:id={bad}"),
            ] {
                assert_eq!(parse(body.as_bytes()), None, "{body}");
            }
        }
        // Without a value it is no pair, as elsewhere.
        assert_eq!(parse(b"state=clear:id"), Some(Message::Clear(None)));
    }

    #[test]
    fn texts_are_whole_or_the_report_is_none() {
        let msg = |v: &str| set(&format!("state=done:msg={v}")).map(|r| r.msg);
        assert_eq!(msg("UGxhbg"), Some(Some("Plan".into())), "no padding");
        assert_eq!(msg("5a6J5YWo"), Some(Some("安全".into())));
        assert_eq!(msg(""), Some(None));
        for bad in [
            "a", "QQ=", "YQpi", "wps=", "/w==", "Y", "====", "QQ=Q", "4pg=", "7aCA", "wK8=",
        ] {
            assert_eq!(msg(bad), None, "{bad}");
        }
        assert_eq!(state("state=done:title=a"), None);
        // Also where nothing is said, or another follows.
        assert_eq!(parse(b"state=clear:msg=Y"), None);
        assert_eq!(state("state=done:msg=AA==:msg=b2s="), Some(State::Done));
        // What hides a part, or turns it round, is taken out.
        let hidden =
            STANDARD.encode("a\u{202e}b\u{200b}c\u{e0041}\u{2028}d \u{645}\u{200c}\u{627}");
        assert_eq!(
            msg(&hidden),
            Some(Some("abcd \u{645}\u{200c}\u{627}".into()))
        );
    }

    #[test]
    fn nothing_is_longer_than_agreed() {
        let idle = |rest: &str| state(&format!("state=idle:{rest}")).is_some();
        assert!(idle(&format!("{}=1", "a".repeat(16))));
        assert!(!idle(&format!("{}=1", "a".repeat(17))));
        assert!(!idle(&format!("app=@{}", "a".repeat(32))));
        assert!(idle(&format!("title={}", "QUFB".repeat(64))));
        assert!(!idle(&format!("title={}", "QUFB".repeat(65))));
        assert!(idle(&format!("msg={}QUE", "QUFB".repeat(682))));
        assert!(!idle(&format!("msg={}QUFB", "QUFB".repeat(682))));
        // A limit counts even where a later pair replaces the value.
        assert!(!idle(&format!("app={}:app=b", "a".repeat(33))));
        let head = "state=idle:".len();
        assert!(idle(&"x".repeat(MAX_BODY - head)));
        assert!(!idle(&"x".repeat(MAX_BODY - head + 1)));
    }

    #[test]
    fn the_query_and_its_answer() {
        assert_eq!(parse(b"?"), Some(Message::Query));
        for no in ["?:id=secret", "?:states=idle", "??", "?x"] {
            assert_eq!(parse(no.as_bytes()), None, "{no}");
        }
        let text = answer(false);
        assert_eq!(text.len(), 80);
        assert_eq!(
            text,
            "\x1b]7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth\x1b\\"
        );
        assert!(answer(true).ends_with("auth\x07"));
        // Two terminals do not answer each other.
        let body = text
            .trim_start_matches("\x1b]7501;")
            .trim_end_matches("\x1b\\");
        assert_eq!(parse(body.as_bytes()), None);
    }

    #[test]
    fn what_is_written_reads_the_same() {
        let body = |s: &str| {
            let s = s.strip_prefix("\x1b]7501;").expect("its start");
            s.strip_suffix("\x1b\\").expect("its end").to_owned()
        };
        let messages = [
            Message::Query,
            Message::Clear(None),
            Message::Clear(Some(id("a/b"))),
            Message::Set(None, Record::new(State::Idle)),
            Message::Set(
                Some(id("deploy")),
                Record {
                    state: State::Blocked,
                    kind: Some(Kind::Question),
                    progress: Some(100),
                    app: Some("termos".into()),
                    title: Some("Deploy".into()),
                    msg: Some("wirklich? \u{5b89}\u{5168}".into()),
                },
            ),
        ];
        for m in messages {
            assert_eq!(parse(body(&m.sequence()).as_bytes()), Some(m));
        }
        assert_eq!(plain(" two\nlines\u{202e} ", MAX_MSG), "two lines");
        assert_eq!(plain("\u{5b89}\u{5168}", 5), "\u{5b89}");
    }

    #[test]
    fn a_part_counts_only_when_it_needs_the_user() {
        let mut r = Records::default();
        let say = |r: &mut Records, body: &str| {
            r.apply(parse(body.as_bytes()).expect("a report"));
            r.sum().map(|s| (s.state, s.app))
        };
        let app = |s: State| Some((s, Some("claude-code".to_owned())));
        // A dev server beside a turn that is over, and alone.
        assert_eq!(say(&mut r, "state=working:id=server"), None);
        assert_eq!(say(&mut r, "state=done:app=claude-code"), app(State::Done));
        assert_eq!(say(&mut r, "state=error:id=tests/unit"), app(State::Error));
        assert_eq!(
            say(&mut r, "state=blocked:id=tests/lint:app=lint"),
            Some((State::Blocked, Some("lint".into())))
        );
        assert_eq!(say(&mut r, "state=clear:id=tests"), app(State::Done));
        // Its own word is as urgent.
        assert_eq!(
            say(&mut r, "state=blocked:app=claude-code"),
            app(State::Blocked)
        );
        assert_eq!(
            say(&mut r, "state=blocked:id=x:app=other"),
            app(State::Blocked)
        );
        assert_eq!(say(&mut r, "state=clear"), None);
        assert!(r.is_empty());
        // Without its own word a part's is all there is; its program is the
        // one above it.
        say(&mut r, "state=working:id=build:app=cargo");
        assert_eq!(
            say(&mut r, "state=error:id=build/test/unit"),
            Some((State::Error, Some("cargo".into())))
        );
    }

    #[test]
    fn what_was_said_is_no_news() {
        let mut r = Records::default();
        let mut news = |body: &str| {
            r.apply(parse(body.as_bytes()).expect("a report"));
            (r.is_news(), r.sum().map(|s| s.state))
        };
        assert_eq!(news("state=done"), (true, Some(State::Done)));
        assert_eq!(news("state=done:msg=b2s="), (false, Some(State::Done)));
        assert_eq!(news("state=blocked:id=a"), (true, Some(State::Blocked)));
        // The part has its answer: what stood before still stands.
        assert_eq!(news("state=working:id=a"), (false, Some(State::Done)));
        // One that ends behind a question has not been told.
        assert_eq!(news("state=error:id=a"), (true, Some(State::Error)));
        assert_eq!(news("state=working"), (false, Some(State::Error)));
        assert_eq!(news("state=done"), (false, Some(State::Error)));
        assert!(r.failures_seen() && !r.failures_seen());
        assert_eq!(r.sum().map(|s| s.state), Some(State::Done));
        assert!(r.is_news());
        r.apply(parse(b"state=error").expect("a report"));
        assert!(!r.failures_seen(), "its own failure stands");
    }

    #[test]
    fn records_end_and_are_few() {
        let mut r = Records::default();
        let say = |r: &mut Records, body: String| {
            r.apply(parse(body.as_bytes()).expect("a report"));
        };
        for s in State::ALL {
            say(&mut r, format!("state={}:id={}", s.word(), s.word()));
        }
        r.ended();
        assert_eq!(r.len(), 2, "done and error still stand");
        r.clear();
        // The one said longest ago goes, and one said again is not that.
        for n in 0..MAX_RECORDS {
            say(&mut r, format!("state=error:id=n{n}"));
        }
        say(&mut r, "state=error:id=n0".into());
        say(&mut r, "state=error:id=more".into());
        assert_eq!(r.len(), MAX_RECORDS);
        let has = |r: &Records, name: &str| r.0.iter().any(|k| k.id == Some(id(name)));
        assert!(has(&r, "n0") && !has(&r, "n1") && has(&r, "n2"));
        // `a` does not take `ab` along.
        say(&mut r, "state=error:id=a/b".into());
        say(&mut r, "state=error:id=ab".into());
        say(&mut r, "state=clear:id=a".into());
        assert!(has(&r, "ab") && !has(&r, "a/b"));
    }

    #[test]
    fn no_text_of_it_is_in_a_log() {
        let m = parse(b"state=error:id=secret-id:title=c2VjcmV0:msg=c2VjcmV0").expect("a report");
        let mut r = Records::default();
        r.apply(m.clone());
        for text in [format!("{m:?}"), format!("{r:?}"), format!("{:?}", r.sum())] {
            assert!(text.contains("Error") && !text.contains("secret"), "{text}");
        }
    }
}
