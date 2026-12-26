// SPDX-License-Identifier: GPL-3.0-or-later
//! The whole output of the commands that TermOS and its agent run in a
//! project (D-134), one file for each run in `<state>/runs`.
//!
//! An agent gets the end of an output, which often lacks the first error.
//! With the run's id it reads any part of the rest, or searches it.
//!
//! - Lines are plain text, and masked before they are written (D-017).
//! - A file holds [`MAX_LOG`] at most: the start and the end of a longer
//!   output.
//! - The last [`KEPT`] runs stay, for [`MAX_AGE`] at most (D-133), readable
//!   by the user only.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::fs::TryLockError;
use std::io::{self, BufRead as _, BufWriter, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, SystemTime};

use regex::Regex;

use crate::redact::{MARK, Redactor};

/// Runs kept.
pub const KEPT: usize = 50;
/// How long one is kept.
pub const MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// The most of one run kept: its start, and its end.
pub const MAX_LOG: usize = START + END;
const START: usize = 8 * 1024 * 1024;
const END: usize = 2 * 1024 * 1024;
/// The longest line kept.
const MAX_LINE: usize = 16 * 1024;
/// Taken in besides, so that a secret at the cut is masked as a whole.
const SPARE: usize = 4 * 1024;
/// The most lines [`RunLogs::read`] gives at once, the most characters of
/// each, and the most bytes in all: it goes to a model.
pub const MAX_READ: usize = 1000;
const READ_LINE: usize = 500;
const READ_BYTES: usize = 30 * 1024;
/// How many lines after a private key's header its lines are looked for.
const KEY_LINES: usize = 1000;
/// Short lines a private key can have between its long ones: its own
/// headers and the end of its text.
const HELD: usize = 6;

/// Terminal output made plain text as it comes: escape sequences removed,
/// a carriage return overwrites the line (progress bars), a backspace
/// erases.
#[derive(Debug, Default)]
pub struct Plain {
    line: String,
    state: State,
    /// A carriage return, unless a line feed follows.
    back: bool,
    /// The start of a character whose rest has not come yet.
    partial: Vec<u8>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq)]
enum State {
    #[default]
    Text,
    Esc,
    Csi,
    /// OSC, DCS, APC, PM, SOS: until BEL or ST.
    Str,
    StrEsc,
}

impl Plain {
    /// Takes `bytes`; `line` gets each line that is complete.
    pub fn feed(&mut self, bytes: &[u8], line: &mut dyn FnMut(&str)) {
        self.partial.extend_from_slice(bytes);
        let mut all = std::mem::take(&mut self.partial);
        let mut from = 0;
        while from < all.len() {
            match std::str::from_utf8(&all[from..]) {
                Ok(text) => {
                    self.text(text, line);
                    from = all.len();
                }
                Err(e) => {
                    let good = from + e.valid_up_to();
                    if let Ok(text) = std::str::from_utf8(&all[from..good]) {
                        self.text(text, line);
                    }
                    match e.error_len() {
                        Some(bad) => {
                            self.text("\u{fffd}", line);
                            from = good + bad;
                        }
                        None => {
                            self.partial = all.split_off(good);
                            return;
                        }
                    }
                }
            }
        }
    }

    fn text(&mut self, text: &str, line: &mut dyn FnMut(&str)) {
        for c in text.chars() {
            match self.state {
                State::Text => {
                    if std::mem::take(&mut self.back) && !matches!(c, '\n' | '\r') {
                        self.line.clear();
                    }
                    match c {
                        '\x1b' => self.state = State::Esc,
                        '\n' => {
                            line(self.line.trim_end());
                            self.line.clear();
                        }
                        '\r' => self.back = true,
                        '\x08' => {
                            self.line.pop();
                        }
                        c if c.is_control() && c != '\t' => {}
                        c if self.line.len() < MAX_LINE + SPARE => self.line.push(c),
                        _ => {}
                    }
                }
                State::Esc => {
                    self.state = match c {
                        '[' => State::Csi,
                        ']' | 'P' | '_' | '^' | 'X' => State::Str,
                        // `ESC ( B`, which `tput sgr0` prints: one more.
                        ' '..='/' => State::Esc,
                        _ => State::Text,
                    }
                }
                State::Csi => {
                    if ('\x40'..='\x7e').contains(&c) {
                        self.state = State::Text;
                    }
                }
                State::Str => match c {
                    '\x07' => self.state = State::Text,
                    '\x1b' => self.state = State::StrEsc,
                    _ => {}
                },
                State::StrEsc => {
                    self.state = if c == '\\' { State::Text } else { State::Str };
                }
            }
        }
    }

    /// The line that has not ended yet, as far as it has come.
    pub fn unfinished(&self) -> &str {
        self.line.trim_end()
    }

    /// The last line, when nothing ended it.
    pub fn finish(&mut self, line: &mut dyn FnMut(&str)) {
        if !self.line.trim_end().is_empty() {
            line(self.line.trim_end());
        }
        self.line.clear();
    }
}

/// Masks an output line by line: known values and shapes ([`Redactor`]),
/// and the lines of a private key, which do not look like one by
/// themselves. Whatever stands before them on the line (`cat -n`, a
/// container's name, `E   `), they go.
#[derive(Debug, Default)]
pub struct LineMask {
    mask: Redactor,
    /// For so many lines more, those of a key are looked for. 0: no header
    /// was seen.
    left: usize,
    /// Right after its header or a line of it.
    inside: bool,
    /// A line of it came, not only its header.
    body: bool,
    /// Short lines right after those, masked, and how long they were: the
    /// key's too when more of it follows.
    held: Vec<(String, usize)>,
}

impl LineMask {
    pub fn new(mask: Redactor) -> Self {
        Self {
            mask,
            ..Self::default()
        }
    }

    /// Takes a line. `out` gets those to show, now or with a later line,
    /// each with its length before it was masked.
    pub fn line(&mut self, l: &str, out: &mut dyn FnMut(String, usize)) {
        if self.left == 0 {
            self.outside(l, out);
            return;
        }
        self.left -= 1;
        if let Some(end) = KEY_END.find(l) {
            self.hide(out);
            self.left = 0;
            // `cat a.pem b.pem` can put the next header on the same line.
            if KEY_HEADER.is_match(&l[end.end()..]) {
                self.outside(&l[end.end()..], out);
            }
        } else if KEY_HEADER.is_match(l) {
            self.release(out);
            self.outside(l, out);
        } else if is_key_line(l) {
            self.hide(out);
            self.inside = true;
            self.body = true;
        } else if self.inside {
            self.held.push((self.mask.text(l), l.len()));
            if self.held.len() > HELD || self.left == 0 {
                self.release(out);
            }
        } else {
            out(self.mask.text(l), l.len());
        }
    }

    /// The output has ended.
    pub fn finish(&mut self, out: &mut dyn FnMut(String, usize)) {
        self.release(out);
        self.left = 0;
    }

    /// A line that is not in a key; it can start one.
    fn outside(&mut self, l: &str, out: &mut dyn FnMut(String, usize)) {
        // From the header on it is masked, what is before it stays.
        out(self.mask.text(l), l.len());
        let after = KEY_HEADER.find_iter(l).last().map(|m| &l[m.end()..]);
        if after.is_some_and(|a| !KEY_END.is_match(a)) {
            self.left = KEY_LINES;
            self.inside = true;
            self.body = false;
        }
    }

    /// More of the key: what was held is its too.
    fn hide(&mut self, out: &mut dyn FnMut(String, usize)) {
        self.held.clear();
        if !self.inside {
            out(MARK.to_owned(), 0);
        }
    }

    /// No more of the key: what was held is not its own, but for the end of
    /// its text, a short line.
    fn release(&mut self, out: &mut dyn FnMut(String, usize)) {
        for (i, (l, n)) in std::mem::take(&mut self.held).into_iter().enumerate() {
            let last = l.split_whitespace().last().unwrap_or_default();
            if i == 0 && self.body && !last.is_empty() && last.chars().all(is_base64) {
                out(MARK.to_owned(), 0);
            } else {
                out(l, n);
            }
        }
        self.inside = false;
        self.body = false;
    }
}

static KEY_HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"-----BEGIN (?:[A-Z0-9]+ )*PRIVATE KEY(?: BLOCK)?-----")
        .expect("a valid built-in pattern")
});
static KEY_END: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"-----END (?:[A-Z0-9]+ )*PRIVATE KEY(?: BLOCK)?-----")
        .expect("a valid built-in pattern")
});

fn is_base64(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '=')
}

/// Whether a long piece of base64 is in the line.
fn is_key_line(l: &str) -> bool {
    l.split(|c| !is_base64(c)).any(is_key_piece)
}

/// A path has more slashes, a hash no capitals.
fn is_key_piece(w: &str) -> bool {
    let has = |f: fn(&char) -> bool| w.chars().any(|c| f(&c));
    w.len() >= 24
        && has(char::is_ascii_uppercase)
        && has(char::is_ascii_lowercase)
        && (has(char::is_ascii_digit) || w.len() >= 60)
        && w.matches('/').count() * 10 <= w.len()
}

/// Masks one line of which nobody knows what stands above it: it can be out
/// of the middle of a private key, so what looks like a piece of one goes.
pub fn mask_alone(mask: &Redactor, l: &str) -> String {
    hide_pieces(&mask.text(l)).into_owned()
}

fn hide_pieces(l: &str) -> Cow<'_, str> {
    static PIECE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new("[A-Za-z0-9+/=]{24,}").expect("a valid built-in pattern"));
    let hide = |c: &regex::Captures<'_>| {
        let piece = &c[0];
        if is_key_piece(piece) { MARK } else { piece }.to_owned()
    };
    PIECE.replace_all(l, hide)
}

/// Hides the private keys in a file that is read in parts: a part can begin in
/// the middle of one. Each line stays one, so their numbers stay, too.
#[derive(Debug, Default)]
pub struct KeyLines {
    /// For so many lines more, those of a key are looked for.
    left: usize,
    /// The line before was one of it.
    body: bool,
}

impl KeyLines {
    /// Takes all the lines from the first one on, whichever are shown.
    pub fn hide<'a>(&mut self, l: &'a str) -> Cow<'a, str> {
        let header = l
            .contains("PRIVATE KEY")
            .then(|| KEY_HEADER.find_iter(l).last())
            .flatten()
            // A key in one line is known as it is.
            .filter(|h| !KEY_END.is_match(&l[h.end()..]));
        if let Some(h) = header {
            self.left = KEY_LINES;
            self.body = false;
            let after = hide_pieces(&l[h.end()..]);
            return format!("{}{MARK}{after}", &l[..h.start()]).into();
        }
        if self.left == 0 {
            return l.into();
        }
        self.left = if KEY_END.is_match(l) {
            0
        } else {
            self.left - 1
        };
        // The end of its text is a short line.
        if self.body && !l.is_empty() && l.chars().all(is_base64) {
            return MARK.into();
        }
        let shown = hide_pieces(l);
        self.body = shown != l;
        shown
    }
}

/// The folder of the runs' logs.
#[derive(Debug, Clone)]
pub struct RunLogs {
    dir: PathBuf,
}

/// What to read of a run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Query {
    /// The first line (from 1); without it, the last ones.
    pub from: Option<usize>,
    /// How many lines ([`MAX_READ`] at most).
    pub lines: usize,
    /// Only lines with this text in them, whatever its case.
    pub search: Option<String>,
}

impl RunLogs {
    pub fn new(state_dir: &Path) -> Self {
        Self {
            dir: state_dir.join("runs"),
        }
    }

    /// A log for a run of `command` in `cwd`. Without a file (a full disk)
    /// it still keeps the end of the output.
    pub fn start(&self, command: &str, cwd: &Path, mask: Redactor) -> RunLog {
        let own = format!("$ {}   (in {})", mask.command(command), cwd.display());
        self.begin(&own, mask)
    }

    /// Keeps a `text` that no program printed, such as a page that was
    /// fetched: `what` says what it is. `text` is masked already, and of it
    /// `shown` bytes were seen. The id to read it by, and the line from which
    /// on it was not seen. `None`: it could not be kept.
    pub fn keep(
        &self,
        what: &str,
        text: &str,
        shown: usize,
        mask: Redactor,
    ) -> Option<(String, usize)> {
        let mut log = self.begin(&mask.text(what), mask);
        let (mut at, mut from) = (0, None);
        for l in text.split('\n') {
            // A page can be one line, and of a line only so much is read.
            for piece in pieces(l, READ_LINE) {
                at += piece.len();
                if at > shown && from.is_none() {
                    from = Some(log.lines + 1);
                }
                log.line(Stream::Out, piece, &mut |_, _| {});
            }
            at += 1;
        }
        let from = from.unwrap_or(log.lines);
        Some((log.finish("the end", 0).id?, from))
    }

    fn begin(&self, own: &str, mask: Redactor) -> RunLog {
        self.prune(KEPT - 1);
        let made = self.create();
        if let Err(e) = &made {
            tracing::warn!("no log of a run in {}: {e}", self.dir.display());
        }
        let (id, file) = made.ok().unzip();
        let path = id.as_deref().map(|id| self.file(id));
        let mut log = RunLog {
            id,
            file: file.map(BufWriter::new),
            path,
            mask: [LineMask::new(mask.clone()), LineMask::new(mask)],
            plain: [Plain::default(), Plain::default()],
            written: 0,
            written_lines: 0,
            lines: 0,
            end: VecDeque::new(),
            end_size: 0,
        };
        log.line(Stream::Out, own, &mut |_, _| {});
        log
    }

    fn create(&self) -> io::Result<(String, std::fs::File)> {
        std::fs::create_dir_all(&self.dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o700))?;
        }
        let mut last = None;
        for _ in 0..8 {
            let id = new_id();
            let mut open = std::fs::File::options();
            open.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                open.mode(0o600);
            }
            match open.open(self.file(&id).with_extension(RUNNING)) {
                Ok(f) => {
                    // For as long as the run goes on ([`RunLogs::prune`]).
                    let _ = f.try_lock();
                    return Ok((id, f));
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => last = Some(e),
                Err(e) => return Err(e),
            }
        }
        Err(last.unwrap_or_else(|| io::Error::other("no free name")))
    }

    fn file(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.log"))
    }

    /// Removes all but the newest `keep` logs, and those too old. A run
    /// that goes on is not counted.
    pub fn prune(&self, keep: usize) {
        let all: Vec<(SystemTime, PathBuf)> = std::fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
            .collect();
        let is = |p: &Path, what: &str| p.extension().is_some_and(|x| x == what);
        let (mut logs, going): (Vec<_>, Vec<_>) = all
            .into_iter()
            .filter(|(_, p)| is(p, "log") || is(p, RUNNING))
            .partition(|(_, p)| is(p, "log"));
        // Left by a TermOS that ended before the run did; but a server in a
        // pane can also be quiet for days.
        let goes_on = |p: &Path| {
            let file = std::fs::File::options().write(true).open(p);
            file.is_ok_and(|f| matches!(f.try_lock(), Err(TryLockError::WouldBlock)))
        };
        for (at, path) in going {
            if at.elapsed().is_ok_and(|a| a > LEFT_AGE) && !goes_on(&path) {
                let _ = std::fs::remove_file(path);
            }
        }
        logs.sort();
        let now = SystemTime::now();
        let many = logs.len().saturating_sub(keep);
        for (i, (at, path)) in logs.iter().enumerate() {
            let old = now.duration_since(*at).is_ok_and(|age| age > MAX_AGE);
            if i < many || old {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    /// Lines of the run `id`, each with its number, after a line that says
    /// which they are.
    pub fn read(&self, id: &str, q: &Query) -> Result<String, String> {
        self.read_within(id, q, READ_BYTES)
    }

    /// The same in about `most` bytes, for who has less room.
    pub fn read_within(&self, id: &str, q: &Query, most: usize) -> Result<String, String> {
        let most = most.min(READ_BYTES);
        self.prune(KEPT);
        if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric()) {
            return Err(format!("{id:?} is not the id of a run"));
        }
        let file = match std::fs::File::open(self.file(id)) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if self.file(id).with_extension(RUNNING).exists() {
                    return Err(format!(
                        "run {id} goes on: its output can be read here when it has ended"
                    ));
                }
                return Err(format!(
                    "there is no output of a run {id}: TermOS keeps the last {KEPT}, for {} days",
                    MAX_AGE.as_secs() / 86400
                ));
            }
            Err(e) => return Err(e.to_string()),
        };
        // Twice what is written: a longer file is not one of ours.
        let all: Vec<String> = io::BufReader::new(file.take(2 * MAX_LOG as u64))
            .lines()
            .map_while(Result::ok)
            .collect();
        let max = q.lines.clamp(1, MAX_READ);
        let numbered = all.iter().zip(1usize..);
        let (what, lines): (String, Vec<(&String, usize)>) = match &q.search {
            Some(text) => {
                let wanted = text.to_lowercase();
                let hits: Vec<_> = numbered
                    .filter(|(l, n)| {
                        *n >= q.from.unwrap_or(1) && l.to_lowercase().contains(&wanted)
                    })
                    .collect();
                (
                    format!("{} lines have {text:?}", hits.len()),
                    hits.into_iter().take(max).collect(),
                )
            }
            None => {
                let from = q
                    .from
                    .unwrap_or_else(|| (all.len() + 1).saturating_sub(max))
                    .max(1);
                let shown: Vec<_> = numbered.skip(from - 1).take(max).collect();
                let what = match (shown.first(), shown.last()) {
                    (Some((_, a)), Some((_, b))) => format!("lines {a} to {b}"),
                    _ => format!("nothing from line {from} on"),
                };
                (what, shown)
            }
        };
        let mut body = String::new();
        let mut shown = 0;
        // The end of an output was asked for: it stays, not its start.
        let newest_first = q.search.is_none() && q.from.is_none();
        let mut fits: Vec<String> = Vec::new();
        let in_order: Box<dyn Iterator<Item = &(&String, usize)>> = if newest_first {
            Box::new(lines.iter().rev())
        } else {
            Box::new(lines.iter())
        };
        let mut size = 0;
        for (l, n) in in_order {
            let row = format!("{n:>6}  {}\n", part_of(l, q.search.as_deref()));
            size += row.len();
            // One line at least, or nobody would get any further.
            if size > most && shown > 0 {
                break;
            }
            shown += 1;
            fits.push(row);
        }
        if newest_first {
            fits.reverse();
        }
        body.extend(fits);
        let mut out = format!("[run {id}: {what}, of {}", all.len());
        if shown < lines.len() {
            let next = if newest_first {
                format!("only the last {shown} fit")
            } else {
                let next = lines.get(shown).map_or(0, |(_, n)| *n);
                format!("only the first {shown} fit; go on with from {next}")
            };
            out.push_str(&format!("; {next}"));
        } else if q.search.is_some() && lines.len() == max {
            out.push_str(&format!("; the first {max} follow"));
        }
        out.push_str("]\n");
        out.push_str(&body);
        Ok(out)
    }
}

/// How long a log that nothing is written to stays when nobody finished it.
const LEFT_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// A run's file while it goes on.
const RUNNING: &str = "part";

/// At most [`READ_LINE`] characters of a line: its start, or what is around
/// the text searched for.
fn part_of(l: &str, search: Option<&str>) -> String {
    let n = l.chars().count();
    if n <= READ_LINE {
        return l.to_owned();
    }
    let hit = search
        .and_then(|s| {
            let lower = l.to_lowercase();
            let at = lower.find(&s.to_lowercase())?;
            Some(lower[..at].chars().count())
        })
        .unwrap_or(0);
    let from = hit.saturating_sub(READ_LINE / 3).min(n - READ_LINE);
    let part: String = l.chars().skip(from).take(READ_LINE).collect();
    format!(
        "{}{part}… ({n} characters)",
        if from > 0 { "…" } else { "" }
    )
}

/// `l` in pieces of at most `most` characters.
fn pieces(l: &str, most: usize) -> impl Iterator<Item = &str> {
    let mut rest = Some(l);
    std::iter::from_fn(move || {
        let l = rest?;
        let end = l.char_indices().nth(most).map_or(l.len(), |(i, _)| i);
        rest = (end < l.len()).then(|| &l[end..]);
        Some(&l[..end])
    })
}

/// Eight random letters and digits, easy to repeat.
fn new_id() -> String {
    use std::hash::{BuildHasher as _, Hasher as _};
    // Keyed at random by the standard library.
    let mut n = std::hash::RandomState::new().build_hasher().finish();
    (0..8)
        .map(|_| {
            let c = b"abcdefghijkmnpqrstuvwxyz23456789"[(n % 32) as usize];
            n /= 32;
            char::from(c)
        })
        .collect()
}

/// The output of one run, as it comes.
#[derive(Debug)]
pub struct RunLog {
    /// For [`RunLogs::read`]; `None`: it is not kept.
    pub id: Option<String>,
    file: Option<BufWriter<std::fs::File>>,
    /// Where its file is once it has ended.
    path: Option<PathBuf>,
    /// One of each for each stream: a program writes to both in pieces of
    /// lines, and between the lines of a key.
    mask: [LineMask; 2],
    plain: [Plain; 2],
    written: usize,
    written_lines: usize,
    lines: usize,
    /// The last lines, all of them until there are [`END`] bytes.
    end: VecDeque<String>,
    end_size: usize,
}

/// Dropped without an end (the user stopped the agent): nobody was told of
/// it. After [`RunLog::finish`] there is no such file.
impl Drop for RunLog {
    fn drop(&mut self) {
        self.file = None;
        if let Some(p) = &self.path {
            let _ = std::fs::remove_file(p.with_extension(RUNNING));
        }
    }
}

/// Which of a program's outputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    Out = 0,
    Err = 1,
}

/// A run that has ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Kept {
    pub id: Option<String>,
    /// Of the whole log, its first line (the command) included.
    pub lines: usize,
    /// The last lines, at most as many as asked for.
    pub tail: Vec<String>,
}

impl RunLog {
    /// Some of its output, as the program wrote it.
    pub fn write(&mut self, bytes: &[u8]) {
        self.write_from(Stream::Out, bytes);
    }

    /// The same, of one of its two streams.
    pub fn write_from(&mut self, stream: Stream, bytes: &[u8]) {
        self.write_shown(stream, bytes, &mut |_, _| {});
    }

    /// The same; `show` gets each line as it is kept, so masked, for those
    /// who look on.
    pub fn write_shown(
        &mut self,
        stream: Stream,
        bytes: &[u8],
        show: &mut dyn FnMut(Stream, &str),
    ) {
        let i = stream as usize;
        let mut plain = std::mem::take(&mut self.plain[i]);
        plain.feed(bytes, &mut |l| self.line(stream, l, show));
        self.plain[i] = plain;
    }

    fn line(&mut self, stream: Stream, l: &str, show: &mut dyn FnMut(Stream, &str)) {
        let i = stream as usize;
        let mut mask = std::mem::take(&mut self.mask[i]);
        mask.line(l, &mut |l, was| self.keep(l, was, &mut |l| show(stream, l)));
        self.mask[i] = mask;
    }

    /// Takes a masked line, which was `was` bytes long.
    fn keep(&mut self, mut l: String, was: usize, show: &mut dyn FnMut(&str)) {
        let cut = was >= MAX_LINE + SPARE;
        if cut || l.len() > MAX_LINE {
            // A secret at the very end was not whole, so not masked.
            let mut to = MAX_LINE.min(l.len().saturating_sub(if cut { SPARE } else { 0 }));
            while !l.is_char_boundary(to) {
                to -= 1;
            }
            l.truncate(to);
            l.push('…');
        }
        show(&l);
        self.lines += 1;
        if self.written + l.len() < START && self.written_lines + 1 == self.lines {
            self.put(&l);
            self.written += l.len() + 1;
            self.written_lines += 1;
        }
        self.end_size += l.len() + 1;
        self.end.push_back(l);
        while self.end_size > END {
            let Some(first) = self.end.pop_front() else {
                break;
            };
            self.end_size -= first.len() + 1;
        }
    }

    /// Nobody needs it: all of the output has been seen.
    pub fn discard(self) {
        drop(self);
    }

    fn put(&mut self, l: &str) {
        if let Some(f) = &mut self.file
            && let Err(e) = writeln!(f, "{l}")
        {
            tracing::warn!("the log of a run ends here: {e}");
            self.file = None;
        }
    }

    /// The run has ended, as `how` says (`exit status 1`); the last `tail`
    /// lines of its output.
    pub fn finish(self, how: &str, tail: usize) -> Kept {
        self.finish_shown(how, tail, &mut |_, _| {})
    }

    /// The same; `show` gets the lines that were still held back.
    pub fn finish_shown(
        mut self,
        how: &str,
        tail: usize,
        show: &mut dyn FnMut(Stream, &str),
    ) -> Kept {
        for stream in [Stream::Out, Stream::Err] {
            let i = stream as usize;
            let mut plain = std::mem::take(&mut self.plain[i]);
            plain.finish(&mut |l| self.line(stream, l, show));
            let mut mask = std::mem::take(&mut self.mask[i]);
            mask.finish(&mut |l, was| self.keep(l, was, &mut |l| show(stream, l)));
        }
        let from = self.end.len().saturating_sub(tail);
        // Not the command, which is the log's own line.
        let own = usize::from(self.lines == self.end.len() && from == 0);
        let last: Vec<String> = self.end.iter().skip(from + own).cloned().collect();
        // The end of a long output, after what has been written already.
        let rest = self.lines - self.written_lines;
        if rest > 0 {
            let kept = rest.min(self.end.len());
            if rest > kept {
                self.put(&format!("[… {} lines are not kept …]", rest - kept));
                self.written_lines += 1;
            }
            for l in self.end.split_off(self.end.len() - kept) {
                self.put(&l);
                self.written_lines += 1;
            }
        }
        self.put(&format!("[{how}]"));
        let kept = self.file.take().is_some_and(|mut f| f.flush().is_ok())
            && self
                .path
                .as_ref()
                .is_some_and(|p| std::fs::rename(p.with_extension(RUNNING), p).is_ok());
        Kept {
            id: self.id.take().filter(|_| kept),
            lines: self.written_lines + 1,
            tail: last,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use secrecy::SecretString;

    fn logs() -> (tempfile::TempDir, RunLogs) {
        let dir = tempfile::tempdir().expect("tempdir");
        let l = RunLogs::new(dir.path());
        (dir, l)
    }

    fn start(l: &RunLogs, mask: Redactor) -> RunLog {
        l.start("make test", Path::new("/p"), mask)
    }

    #[test]
    fn output_becomes_plain_lines_however_it_is_cut() {
        let raw =
            "\x1b[1mbold\x1b(B\x1b[0m\r\n50%\r100%\r\r\nd\u{e9}ne\x1b]0;title\x07!\nab\x08c\n\n  end  "
                .as_bytes();
        let whole = ["bold", "100%", "d\u{e9}ne!", "ac", "", "  end"];
        for size in 1..raw.len() {
            let mut got = Vec::new();
            let mut p = Plain::default();
            for part in raw.chunks(size) {
                p.feed(part, &mut |l| got.push(l.to_owned()));
            }
            p.finish(&mut |l| got.push(l.to_owned()));
            assert_eq!(got, whole, "in parts of {size}");
        }
        let mut got = Vec::new();
        Plain::default().feed(b"a\xffb\n", &mut |l| got.push(l.to_owned()));
        assert_eq!(got, ["a\u{fffd}b"]);
    }

    /// The command line stands above its output, without the password in it.
    #[test]
    fn the_command_of_a_run_is_masked_as_one() {
        let (_dir, logs) = logs();
        let line = "mysql --password swordfish";
        let log = logs.start(line, Path::new("/p"), Redactor::new());
        let id = log.id.clone().expect("an id");
        log.finish("exit status 0", 0);
        let text = std::fs::read_to_string(logs.file(&id)).expect("read");
        assert!(text.starts_with("$ mysql --password [redacted] "), "{text}");
    }

    /// Whoever looks on sees what is kept, not what the program wrote.
    #[test]
    fn what_is_shown_is_masked_too() {
        let (_dir, logs) = logs();
        let mut mask = Redactor::new();
        mask.add(&SecretString::from("plain-looking-canary".to_owned()));
        let mut log = start(&logs, mask);
        let mut seen = Vec::new();
        let mut show = |s: Stream, l: &str| seen.push((s, l.to_owned()));
        log.write_shown(Stream::Out, b"one\nis plain-looking-", &mut show);
        log.write_shown(Stream::Err, b"two\n", &mut show);
        log.write_shown(Stream::Out, b"canary\nthe end", &mut show);
        log.finish_shown("exit status 0", 1, &mut show);
        let expected = [
            (Stream::Out, "one"),
            (Stream::Err, "two"),
            (Stream::Out, "is [redacted]"),
            (Stream::Out, "the end"),
        ];
        assert_eq!(seen, expected.map(|(s, l)| (s, l.to_owned())));
    }

    #[test]
    fn a_run_is_kept_masked_and_read_in_parts() {
        let (dir, logs) = logs();
        let mut mask = Redactor::new();
        mask.add(&SecretString::from("plain-looking-canary".to_owned()));
        let mut log = start(&logs, mask);
        for i in 1..=300 {
            log.write(format!("line {i}\r\n").as_bytes());
        }
        log.write(b"db is plain-looking-");
        log.write(b"canary\n-----BEGIN PRIVATE KEY-----\nMIIabcdef\nxyz\n-----END PRIVATE KEY-----\nError: No");
        let going = log.id.clone().expect("a file");
        let why = logs.read(&going, &Query::default()).expect_err("not yet");
        assert!(why.contains("goes on"), "{why}");
        let kept = log.finish("exit status 2", 3);
        assert_eq!(kept.tail, ["db is [redacted]", "[redacted]", "Error: No"]);
        assert_eq!(kept.lines, 305);
        let id = kept.id.expect("kept");
        let read = |from, lines, search: Option<&str>| {
            logs.read(
                &id,
                &Query {
                    from,
                    lines,
                    search: search.map(str::to_owned),
                },
            )
            .expect("read")
        };
        assert_eq!(
            read(None, 2, None),
            format!(
                "[run {id}: lines 304 to 305, of 305]\n   304  Error: No\n   305  [exit status 2]\n"
            )
        );
        assert_eq!(
            read(Some(1), 2, None),
            format!(
                "[run {id}: lines 1 to 2, of 305]\n     1  $ make test   (in /p)\n     2  line 1\n"
            )
        );
        assert!(read(None, 10, Some("error:")).contains("\n   304  Error: No\n"));
        let many = read(None, 2, Some("LINE 2"));
        assert!(
            many.contains("111 lines have \"LINE 2\", of 305; the first 2 follow"),
            "{many}"
        );
        assert!(read(Some(999), 5, None).contains("nothing from line 999 on"));
        let file = dir.path().join(format!("runs/{id}.log"));
        let text = std::fs::read_to_string(&file).expect("text");
        for secret in ["canary", "MIIabc", "xyz"] {
            assert!(!text.contains(secret), "{secret}");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&file).expect("meta").permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        for bad in ["../x", "", "a/b", "nothere1"] {
            assert!(logs.read(bad, &Query::default()).is_err(), "{bad}");
        }
    }

    #[test]
    fn no_secret_gets_through_in_pieces() {
        let (dir, logs) = logs();
        const KEY: &str = "q8w7e6r5t4y3u2i1o0";
        let mut mask = Redactor::new();
        mask.add(&SecretString::from(KEY.to_owned()));
        let mut log = start(&logs, mask);
        // Both streams at once, each in pieces of lines.
        log.write_from(Stream::Out, format!("GET ?auth={}", &KEY[..9]).as_bytes());
        log.write_from(Stream::Err, b"warning: retry\n");
        log.write_from(Stream::Out, format!("{} ok\n", &KEY[9..]).as_bytes());
        // At the end of what is kept of a line, and at the end of what is
        // taken in of one.
        for at in [MAX_LINE - 5, MAX_LINE + SPARE - 5] {
            log.write(format!("{}{KEY} tail\n", "x".repeat(at)).as_bytes());
        }
        // A line about a key's header is not a key.
        log.write(b"expected \"-----BEGIN PRIVATE KEY-----\" in it\nFAILED one\n");
        log.write(b"error: expected -----BEGIN PRIVATE KEY-----\nFAILED\n\n3\ntwo\n");
        log.write(b"+-----BEGIN RSA PRIVATE KEY-----\n+MIIabc/+9=\n+\n+-----END RSA PRIVATE KEY-----\ndone\n");
        let kept = log.finish("exit status 1", 100);
        let file = dir
            .path()
            .join(format!("runs/{}.log", kept.id.expect("kept")));
        let text = std::fs::read_to_string(file).expect("text");
        for piece in [&KEY[..5], &KEY[9..], "MIIabc"] {
            assert!(!text.contains(piece), "{piece}");
        }
        for line in [
            "GET ?auth=[redacted] ok",
            "warning: retry",
            "FAILED one",
            "error: expected [redacted]",
            "FAILED",
            "3",
            "two",
            "done",
        ] {
            assert!(text.lines().any(|l| l == line), "{line}");
        }
    }

    /// However a program prints it (the review of D-134).
    #[test]
    fn a_private_key_is_hidden_whatever_is_around_it() {
        // Lines as they are in a key of 64 columns; not one.
        let body: Vec<String> = (0..5)
            .map(|i| {
                "Zm9vYmFyMTIzQUJDZGVmZ2hpSktMTU5PUFFSU1RVVldYWVphYmNkZWZnaGlqa2xt"
                    .chars()
                    .cycle()
                    .skip(i * 7)
                    .take(64)
                    .collect()
            })
            .collect();
        let key = |kind: &str| {
            let mut v = vec![format!("-----BEGIN {kind}-----")];
            v.extend(body.iter().cloned());
            v.push("Ab3=".into());
            v.push(format!("-----END {kind}-----"));
            v
        };
        let shown = |lines: &[String]| {
            let mut mask = LineMask::new(Redactor::new());
            let mut out = Vec::new();
            for l in lines {
                mask.line(l, &mut |l, _| out.push(l));
            }
            mask.finish(&mut |l, _| out.push(l));
            out.join("\n")
        };
        type Around = fn(usize, &str) -> String;
        let around: [Around; 7] = [
            |_, l| l.to_owned(),
            |i, l| format!("{:>6}\t{l}", i + 1),
            |_, l| format!("web-1  | {l}"),
            |_, l| format!("E   {l}"),
            |i, l| format!("2026-12-25T10:00:0{i}Z {l}"),
            |_, l| format!("    \"{l}\\n\" \\"),
            |_, l| format!("+{l}"),
        ];
        for kind in ["PRIVATE KEY", "RSA PRIVATE KEY", "PGP PRIVATE KEY BLOCK"] {
            for f in around {
                let mut lines: Vec<String> =
                    key(kind).iter().enumerate().map(|(i, l)| f(i, l)).collect();
                lines.push("FAILED after".into());
                let got = shown(&lines);
                assert!(got.ends_with("FAILED after"), "{got}");
                assert_eq!(got.lines().count(), 2, "{got}");
                assert!(
                    !got.contains("Ab3=") && !got.contains(&body[1][..12]),
                    "{got}"
                );
            }
        }
        // Without its end, with messages between its lines, two in a row.
        let mut lines = key("PRIVATE KEY");
        lines.pop();
        lines.push("make: error".into());
        let got = shown(&lines);
        assert!(
            !got.contains("Ab3=") && got.ends_with("make: error"),
            "{got}"
        );
        let mut lines = Vec::new();
        for l in key("PRIVATE KEY") {
            lines.push(l);
            lines.extend((0..9).map(|i| format!("message {i} of src/lib/Test1/some/where")));
        }
        let got = shown(&lines);
        assert!(
            !got.contains(&body[1][..12]) && got.contains("message 8"),
            "{got}"
        );
        let two = key("PRIVATE KEY").join("\n") + &key("PRIVATE KEY").join("\n");
        let got = shown(&two.lines().map(str::to_owned).collect::<Vec<_>>());
        assert!(!got.contains(&body[1][..12]), "{got}");

        // From one stream, while the other one goes on.
        let (dir, logs) = logs();
        let mut log = start(&logs, Redactor::new());
        for l in key("PRIVATE KEY") {
            log.write_from(Stream::Out, format!("{l}\n").as_bytes());
            log.write_from(Stream::Err, b"one line read\n");
        }
        let id = log.finish("exit status 0", 0).id.expect("kept");
        let text = std::fs::read_to_string(dir.path().join(format!("runs/{id}.log")));
        let text = text.expect("text");
        assert!(
            !text.contains(&body[1][..12]) && !text.contains("Ab3="),
            "{text}"
        );
        assert_eq!(text.matches("one line read").count(), 8);
    }

    #[test]
    fn a_run_stopped_midway_leaves_nothing() {
        let (dir, logs) = logs();
        let mut log = start(&logs, Redactor::new());
        log.write(b"some\n");
        drop(log);
        let left = std::fs::read_dir(dir.path().join("runs")).expect("dir");
        assert_eq!(left.count(), 0);
    }

    #[test]
    fn what_is_read_fits_a_model() {
        let (_dir, logs) = logs();
        let mut log = start(&logs, Redactor::new());
        for i in 0..400 {
            log.write(
                format!("{i} {}ERROR here{}\n", "x".repeat(5000), "y".repeat(5000)).as_bytes(),
            );
        }
        let id = log.finish("exit status 1", 0).id.expect("kept");
        let read = |from, search: Option<&str>| {
            logs.read(
                &id,
                &Query {
                    from,
                    lines: 1000,
                    search: search.map(str::to_owned),
                },
            )
            .expect("read")
        };
        let end = read(None, None);
        assert!(end.len() < READ_BYTES + 200, "{}", end.len());
        assert!(end.contains("only the last") && end.contains("[exit status 1]"));
        let hits = read(None, Some("error HERE"));
        assert!(hits.len() < READ_BYTES + 200 && hits.contains("ERROR here"));
        let next: usize = hits
            .split("go on with from ")
            .nth(1)
            .and_then(|r| r.split(']').next()?.parse().ok())
            .expect("where to go on");
        assert!(read(Some(next), Some("error here")).contains(&format!("\n{next:>6}  ")));
    }

    #[test]
    fn a_key_in_a_file_is_hidden_line_by_line() {
        let piece = "MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQC7VJTUt9Us8cKj";
        let header = "-----BEGIN RSA PRIVATE KEY-----";
        let text = format!(
            "key: {header}\nProc-Type: 4,ENCRYPTED\n  {piece}\n{piece}\nab/1=\n\
             -----END RSA PRIVATE KEY-----\nafter\nab/1=\n{piece}\n\
             if s.contains(\"{header}\") {{\nreturn\n}}"
        );
        let mut keys = KeyLines::default();
        let all: Vec<_> = text.lines().map(|l| keys.hide(l).into_owned()).collect();
        assert_eq!(
            all,
            [
                "key: [redacted]",
                "Proc-Type: 4,ENCRYPTED",
                "  [redacted]",
                "[redacted]",
                "[redacted]",
                "-----END RSA PRIVATE KEY-----",
                "after",
                "ab/1=",
                piece,
                "if s.contains(\"[redacted]\") {",
                "return",
                "}",
            ]
        );
        let one = format!("{header}{piece}-----END RSA PRIVATE KEY-----");
        let mut keys = KeyLines::default();
        assert_eq!(keys.hide(&one), one, "the redactor knows it");
    }

    /// A page that is one line, too.
    #[test]
    fn a_text_is_kept_and_read_on_from_where_it_was_cut() {
        let (_dir, l) = logs();
        let long: String = (0..400).map(|n| format!("é{n:03}")).collect();
        let text = format!("first\nsecond\n{long}\n\nlast");
        let read = |shown: usize| {
            let (id, from) = l
                .keep("fetch_url http://a/", &text, shown, Redactor::new())
                .expect("kept");
            let q = Query {
                from: Some(from),
                lines: 100,
                search: None,
            };
            let out = l.read(&id, &q).expect("read");
            out.lines()
                .skip(1)
                .map(|r| r[8..].to_owned())
                .collect::<Vec<_>>()
        };
        let all = read(0);
        assert_eq!(all[..2], ["first", "second"]);
        assert_eq!(all[2..6].concat(), long);
        assert_eq!(all[6..], ["", "last", "[the end]"]);
        assert_eq!(read("first\n".len()), all[1..]);
        // In the middle of the long line: its piece again, not the one after.
        assert_eq!(read("first\nsecond\n".len() + 700), all[3..]);
        assert_eq!(read(text.len() - 1), all[7..]);
    }

    /// Whoever has little room gets less, but always a line.
    #[test]
    fn less_is_read_where_there_is_less_room() {
        let (_dir, l) = logs();
        let mut log = start(&l, Redactor::new());
        for n in 0..200 {
            log.write(format!("line {n} {}\n", "y".repeat(80)).as_bytes());
        }
        let id = log.finish("exit status 0", 0).id.expect("kept");
        let q = Query {
            from: Some(2),
            lines: 200,
            search: None,
        };
        let some = l.read_within(&id, &q, 1000).expect("read");
        assert!(some.len() < 1200, "{}", some.len());
        assert!(
            some.contains("line 9 ") && some.contains("go on with from 12"),
            "{some}"
        );
        let one = l.read_within(&id, &q, 10).expect("read");
        assert!(
            one.contains("line 0 ") && one.contains("go on with from 3"),
            "{one}"
        );
        assert!(l.read(&id, &q).expect("read").contains("line 199 "));
    }

    #[test]
    fn a_run_that_goes_on_is_not_pushed_out() {
        let (dir, logs) = logs();
        let mut long = start(&logs, Redactor::new());
        long.write(b"started\n");
        for _ in 0..KEPT + 5 {
            start(&logs, Redactor::new()).finish("exit status 0", 0);
        }
        let id = long.finish("exit status 0", 0).id.expect("kept");
        assert!(
            logs.read(
                &id,
                &Query {
                    lines: 9,
                    ..Query::default()
                }
            )
            .is_ok()
        );
        start(&logs, Redactor::new()).discard();
        let left = std::fs::read_dir(dir.path().join("runs")).expect("dir");
        assert!(
            left.flatten()
                .all(|e| e.path().extension().is_some_and(|x| x == "log"))
        );
    }

    #[test]
    fn a_long_output_keeps_its_start_and_its_end() {
        let (dir, logs) = logs();
        let mut log = start(&logs, Redactor::new());
        let filler = "x".repeat(1000);
        for i in 0..14_000 {
            log.write(format!("{i} {filler}\n").as_bytes());
        }
        let kept = log.finish("exit status 0", 1);
        assert!(kept.tail[0].starts_with("13999 "));
        let id = kept.id.expect("kept");
        let file = dir.path().join(format!("runs/{id}.log"));
        let size = std::fs::metadata(&file).expect("meta").len();
        assert!(size < MAX_LOG as u64 + 1000, "{size}");
        let text = std::fs::read_to_string(&file).expect("text");
        assert_eq!(text.lines().count(), kept.lines);
        assert!(text.contains("\n0 x") && text.contains("\n13999 x"));
        let gap = text.lines().find(|l| l.starts_with("[…")).expect("a gap");
        let left_out: usize = gap
            .split(' ')
            .find_map(|w| w.parse().ok())
            .expect("a number");
        // The command, the gap and the end's own lines.
        assert_eq!(kept.lines - 3 + left_out, 14_000);
    }

    #[test]
    fn old_and_many_runs_go() {
        let (dir, logs) = logs();
        let mut ids = Vec::new();
        for _ in 0..KEPT + 3 {
            let id = start(&logs, Redactor::new()).finish("exit status 0", 0).id;
            ids.push(id.expect("kept"));
        }
        let left = || {
            std::fs::read_dir(dir.path().join("runs"))
                .expect("dir")
                .count()
        };
        assert_eq!(left(), KEPT);
        let last = ids.last().expect("one");
        let q = Query {
            lines: 5,
            ..Query::default()
        };
        assert!(logs.read(last, &q).is_ok());
        let file = std::fs::File::options()
            .write(true)
            .open(dir.path().join(format!("runs/{last}.log")))
            .expect("open");
        file.set_modified(SystemTime::now() - MAX_AGE - Duration::from_secs(60))
            .expect("mtime");
        assert!(logs.read(last, &q).expect_err("gone").contains("7 days"));
        assert_eq!(left(), KEPT - 1);

        // One that goes on stays, however long it has printed nothing; one
        // that nobody will finish goes.
        let quiet = start(&logs, Redactor::new());
        let of_nobody = dir.path().join("runs/leftover.part");
        std::fs::write(&of_nobody, "").expect("write");
        let id = quiet.id.clone().expect("a file");
        for file in [dir.path().join(format!("runs/{id}.part")), of_nobody] {
            let file = std::fs::File::options().write(true).open(file);
            let old = SystemTime::now() - LEFT_AGE - Duration::from_secs(60);
            file.expect("open").set_modified(old).expect("mtime");
        }
        assert!(logs.read(&id, &q).expect_err("not yet").contains("goes on"));
        assert!(!dir.path().join("runs/leftover.part").exists());
        quiet.finish("exit status 1", 0);
        assert!(logs.read(&id, &q).is_ok());
    }

    /// Where only this line is known, a piece of a key is masked by its look.
    #[test]
    fn a_line_out_of_a_key_is_masked_alone() {
        let alone = |l: &str| mask_alone(&Redactor::new(), l);
        assert_eq!(
            alone("12\tb3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAA"),
            "12\t[redacted]"
        );
        assert_eq!(alone("password=hunter2hunter2 x"), "password=[redacted] x");
        for plain in [
            "Local: http://localhost:5173/",
            "at 9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822c",
            "/home/ana/Projects/App2/target/debug/build/App2",
        ] {
            assert_eq!(alone(plain), plain);
        }
    }
}
