// SPDX-License-Identifier: GPL-3.0-or-later
//! What the rules come to, worked out without a Mac: a small reader of their
//! language, for tests. It knows the filters that TermOS uses and stops at any
//! other, so a new rule has to be thought about here as well.
//!
//! It is what we believe of macOS, not macOS. What macOS does is in
//! `termos-cli/tests/seatbelt.rs`.

use std::iter::Peekable;
use std::path::Path;
use std::str::Chars;

use super::Rules;

#[derive(Debug, Clone)]
enum Term {
    Word(String),
    Text(String),
    List(Vec<Term>),
}

impl Term {
    fn read(from: &mut Peekable<Chars<'_>>) -> Option<Self> {
        while from.next_if(|c| c.is_whitespace()).is_some() {}
        match from.next()? {
            '(' => {
                let mut all = Vec::new();
                loop {
                    while from.next_if(|c| c.is_whitespace()).is_some() {}
                    if from.next_if_eq(&')').is_some() {
                        return Some(Self::List(all));
                    }
                    all.push(Self::read(from)?);
                }
            }
            // `#"..."`: a regular expression, in which `\\` is one.
            '#' => match Self::read(from)? {
                Self::Text(t) => Some(Self::Text(t)),
                other => panic!("{other:?} after #"),
            },
            '"' => {
                let mut text = String::new();
                loop {
                    match from.next()? {
                        '"' => return Some(Self::Text(text)),
                        '\\' => text.push(from.next()?),
                        c => text.push(c),
                    }
                }
            }
            first => {
                let mut word = String::from(first);
                while let Some(c) = from.next_if(|c| !c.is_whitespace() && !"()\"".contains(*c)) {
                    word.push(c);
                }
                Some(Self::Word(word))
            }
        }
    }

    fn word(&self) -> &str {
        match self {
            Self::Word(w) | Self::Text(w) => w,
            Self::List(_) => panic!("a word was wanted: {self:?}"),
        }
    }
}

/// What a program wants to do, and to what.
#[derive(Debug, Clone, Default)]
pub(super) struct Asked<'a> {
    pub what: &'a str,
    pub path: &'a str,
    /// The name of a service or a setting.
    pub name: &'a str,
    /// What is true of it besides: `pty`, `same-sandbox`, `localhost`,
    /// a port, `unix-socket`, a kind of file, the number of a call.
    pub is: &'a [&'a str],
}

impl Asked<'_> {
    /// Whether `rules` let it. Apple does not say whether a later rule for
    /// `file-write*` wins over an earlier one for `file-write-unlink`, and
    /// others found that it does not. The rules must not depend on it.
    pub(super) fn may(&self, rules: &Rules) -> bool {
        // The trials found that these are let through where no rule names them.
        let is_forgotten = !self.is_a("default");
        let (mut last, mut exact) = (is_forgotten, None);
        for line in &rules.lines {
            let Some(Term::List(all)) = Term::read(&mut line.chars().peekable()) else {
                panic!("no rule: {line}");
            };
            let allows = match all[0].word() {
                "version" => continue,
                "allow" => true,
                "deny" => false,
                other => panic!("{other}: {line}"),
            };
            let is_name = |t: &&Term| matches!(t, Term::Word(_));
            let names: Vec<&str> = all[1..]
                .iter()
                .take_while(is_name)
                .map(Term::word)
                .collect();
            let conditions: Vec<&Term> = all[1 + names.len()..]
                .iter()
                .filter(|t| !matches!(t, Term::List(l) if l[0].word() == "with"))
                .collect();
            // One of them is enough.
            if !(conditions.is_empty() || conditions.iter().any(|c| self.meets(c, rules))) {
                continue;
            }
            if names.contains(&self.what) {
                exact = Some(allows);
            }
            if names.iter().any(|n| self.is_a(n)) {
                last = allows;
            }
        }
        if let Some(exact) = exact {
            assert_eq!(exact, last, "{self:?} depends on which rule wins");
        }
        last
    }

    fn is_a(&self, name: &str) -> bool {
        let forgotten = ["process-info", "system-fcntl"];
        match name.strip_suffix('*') {
            Some(start) => self.what.starts_with(start),
            None if name == "default" => !forgotten.iter().any(|f| self.what.starts_with(f)),
            None => self.what == name,
        }
    }

    fn meets(&self, condition: &Term, rules: &Rules) -> bool {
        let Term::List(all) = condition else {
            panic!("no condition: {condition:?}");
        };
        let rest = &all[1..];
        let text = |t: &Term| match t {
            Term::List(l) if l[0].word() == "param" => {
                let known = rules.params.iter().find(|(name, _)| name == l[1].word());
                known.expect("a parameter").1.clone()
            }
            other => other.word().to_owned(),
        };
        let first = || text(&rest[0]);
        let is = |what: &str| self.is.contains(&what);
        match all[0].word() {
            "require-all" => rest.iter().all(|c| self.meets(c, rules)),
            "require-not" => !self.meets(&rest[0], rules),
            "subpath" => Path::new(self.path).starts_with(first()),
            "literal" | "path" | "path-literal" => self.path == first(),
            "regex" => {
                let known = regex::Regex::new(&first()).expect("a regular expression");
                known.is_match(self.path)
            }
            "extension" => first() == "com.apple.sandbox.pty" && is("pty"),
            "vnode-type" | "target" | "socket-domain" => is(&first()),
            "socket-protocol" => first() == "2",
            "sysctl-name" | "global-name" => self.name == first(),
            "sysctl-name-prefix" => self.name.starts_with(&first()),
            "xpc-service-name-prefix" => is("xpc-service"),
            "ipc-posix-name-prefix" => self.name.starts_with(&first()),
            "ipc-posix-name-regex" => regex::Regex::new(&first())
                .expect("a regular expression")
                .is_match(self.name),
            "ioctl-command" | "fcntl-command" => rest.iter().any(|n| is(n.word())),
            "local" | "remote" => match rest[0].word() {
                "ip" => match rest[1].word().split_once(':') {
                    Some(("localhost", port)) => is("localhost") && (port == "*" || is(port)),
                    other => panic!("{other:?}"),
                },
                "unix-socket" => {
                    is("unix-socket") && rest[1..].iter().all(|c| self.meets(c, rules))
                }
                other => panic!("{other}"),
            },
            other => panic!("a condition that this reader does not know: {other}"),
        }
    }
}
