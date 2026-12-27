// SPDX-License-Identifier: GPL-3.0-or-later
//! Keeps secrets out of what TermOS writes down (D-017).
//!
//! Audit records, conversation files and the agent window show tool
//! arguments and results. Before any of them is stored, the [`Redactor`]
//! replaces the values of the keys this session resolved, and text shaped
//! like a credential (API keys, bearer tokens, private key blocks,
//! `password=…` assignments), with `[redacted]`.
//!
//! [`credential`] is stricter, for a check that stops a commit (D-131): only
//! shapes that are a credential and nothing else. Hiding too much of a log
//! does no harm; a false alarm on every commit teaches people to skip it.

use std::sync::LazyLock;

use regex::Regex;
use secrecy::{ExposeSecret, SecretString};
use serde_json::Value;

pub const MARK: &str = "[redacted]";

static PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        // Provider keys and tokens with a recognisable prefix.
        r"\bsk-(?:ant-)?[A-Za-z0-9_\-]{16,}",
        r"\b(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{20,}",
        r"\bgithub_pat_[A-Za-z0-9_]{20,}",
        r"\bglpat-[A-Za-z0-9_\-]{20,}",
        r"\bxox[abeoprs]-[A-Za-z0-9\-]{10,}",
        r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b",
        r"\bAIza[0-9A-Za-z_\-]{30,}",
        r"\bhf_[A-Za-z0-9]{20,}",
        r"\bnpm_[A-Za-z0-9]{36}\b",
        r"\b[rs]k_live_[A-Za-z0-9]{20,}",
        r"\bAGE-SECRET-KEY-1[0-9A-Z]{50,}",
        r"(?i)\bbearer\s+[A-Za-z0-9._~+/=\-]{16,}",
        // A JSON web token.
        r"\beyJ[A-Za-z0-9_\-]{8,}\.eyJ[A-Za-z0-9_\-]{8,}\.[A-Za-z0-9_\-]{8,}",
        r"-----BEGIN (?:[A-Z0-9]+ )*PRIVATE KEY(?: BLOCK)?-----[\s\S]*?(?:-----END (?:[A-Z0-9]+ )*PRIVATE KEY(?: BLOCK)?-----|$)",
    ]
    .iter()
    .map(|p| Regex::new(p).expect("a valid built-in pattern"))
    .collect()
});

/// `name = value` where the name says it is secret: the value goes.
static ASSIGNMENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)\b([A-Za-z0-9_\-]*(?:api[_\-]?key|secret|token|password|passwd|passphrase)[A-Za-z0-9_\-]*)(["']?\s*[:=]\s*["']?)([^\s"',;]{6,})"#,
    )
    .expect("a valid built-in pattern")
});

/// The same for `DB_PASS=…`, `db-pwd: …`, `DB_PASS_PROD=…`. `tests_passed`
/// and `by_pass_cache` are other words, and a render pass is no password
/// ([`is_code`]).
static PASS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"\b((?i:[a-z0-9_\-]*[_\-](?:pass|pwd))|[A-Z0-9_]*_(?:PASS|PWD)(?:[0-9]+|_[A-Z0-9_]+))(["']?\s*[:=]\s*["']?)([^\s"',;]{6,})"#,
    )
    .expect("a valid built-in pattern")
});

/// A word, a name or a path of them (`self.shadow_pass`, `&RenderPass`), or
/// what is called or has a type (`device.begin(…)`). With a digit in it, it
/// may be a password.
static CODE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^:|^[&*]?[A-Za-z_]+(?:(?:::|\.)[A-Za-z_]+)*(?:$|[(<])")
        .expect("a valid built-in pattern")
});

/// Whether the value after a name that ends in `_pass` is code or a word:
/// not in `NAME=value` as a shell has it, nor in quotes.
fn is_code(sep: &str, value: &str) -> bool {
    sep != "=" && !sep.ends_with(['"', '\'']) && CODE.is_match(value)
}

/// An option whose value is a secret.
const OPTION: &str =
    r"--?(?:[a-z0-9]+[_\-])*(?:api[_\-]?key|secret|token|password|passwd|passphrase)";

/// `--password VALUE`: the next word goes, also as an argument of its own
/// (`["--password", "VALUE"]`).
static FLAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r#"(?i)(^|[\s"'])({OPTION})([ \t]+["']?|["'],?[ \t]*["'])([^\s"',;<\[\-][^\s"',;]{{5,}})"#,
    ))
    .expect("a valid built-in pattern")
});

static ONLY_OPTION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!("(?i)^{OPTION}$")).expect("a valid built-in pattern"));

/// A password in a place of its own: in an address
/// (`postgres://user:PASSWORD@host`, up to the last `@` of it), in a header
/// with name and password. The part before it stays.
static IN_PLACE: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r#"(?i)\b([a-z][a-z0-9+.\-]*://[^\s:/@"'`<>,;(){}\[\]?#\\]{0,64}:)([^\s/"<>`\\]{3,})(@)"#,
        r#"(?i)\b(authorization["']?\s*[:=]\s*["']?basic\s+)([a-z0-9+/=]{8,})()"#,
    ]
    .iter()
    .map(|p| Regex::new(p).expect("a valid built-in pattern"))
    .collect()
});

/// What stands after an address: `?state=open&page=2`.
static QUERY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"[?&][^\s"'<>`\\]+"#).expect("a valid built-in pattern"));

static SIGN_IN_VALUE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"([?&](?:state|code)=)([A-Za-z0-9._~%+/\-]{16,})")
        .expect("a valid built-in pattern")
});

/// Whether `query` is of a sign-in in the browser: of the page, or of the way
/// back from it. `state` and `code` alone are words of many addresses.
fn is_of_a_sign_in(query: &str) -> bool {
    let has = |name: &str| {
        let mut all = query.split(['?', '&']);
        all.any(|p| p.split_once('=').is_some_and(|(k, _)| k == name))
    };
    let of_the_page = [
        "client_id",
        "response_type",
        "redirect_uri",
        "code_challenge",
    ];
    has("state") && has("code") || of_the_page.iter().any(|n| has(n))
}

/// `3000,bob` in `http://localhost:3000,bob@example.org`: a port, and what
/// comes after the address.
static PORT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9]{1,5}[,;(){}\[\]?#'|]").expect("a valid built-in pattern"));

/// A `curl` command, also over several lines, by `\` at their end or in
/// quotes.
static CURL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)\bcurl\b(?:"(?:[^"\\]|\\[\s\S])*"|'[^']*'|\\\r?\n|[^\n"'\\]|["'\\])*"#)
        .expect("a valid built-in pattern")
});

/// Its `-u user:PASSWORD`, also with other letters (`-su`).
static CURL_USER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)(\s(?:-[a-z]*u|--user|--proxy-user)(?:[ =]|\\\r?\n)*["']?[^\s:"'/\\]+:)([^\s"']{3,})"#)
        .expect("a valid built-in pattern")
});

/// A line that goes on with one, where only lines are seen.
static USER_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?m)^(\s*(?:-u|--user|--proxy-user)[ =]+["']?[^\s:"'/]+:)([^\s"']{3,})"#)
        .expect("a valid built-in pattern")
});

/// Whether a value is a word of a sentence: letters in one case, or with a
/// capital (`the argument --token requires a value`).
pub fn is_word(value: &str) -> bool {
    let v = value.trim_end_matches(|c: char| ".:!?)".contains(c));
    let rest = v.strip_prefix(char::is_uppercase).unwrap_or(v);
    v.chars().all(char::is_alphabetic)
        && (rest.chars().all(char::is_lowercase) || v.chars().all(char::is_uppercase))
}

/// What is masked: how sure it has to be that a value is a secret.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Text {
    /// A command line: what comes after `--password` is one.
    Command,
    /// Output, a log, a file.
    Output,
    /// A message, where `token: …` can be plain words.
    Notice,
}

/// Shapes that are only ever a credential, and what each is.
static CREDENTIALS: LazyLock<Vec<(&'static str, Regex)>> = LazyLock::new(|| {
    [
        (
            "a private key",
            r"-----BEGIN (?:[A-Z0-9]+ )*PRIVATE KEY(?: BLOCK)?-----",
        ),
        (
            "an Anthropic key",
            r"\bsk-ant-[A-Za-z0-9]+-[A-Za-z0-9_\-]{32,}",
        ),
        (
            "an OpenAI key",
            r"\bsk-(?:(?:proj|svcacct|admin)-[A-Za-z0-9_\-]{40,}|[A-Za-z0-9]{20}T3BlbkFJ[A-Za-z0-9]{20})",
        ),
        (
            "a GitHub token",
            r"\b(?:gh[pousr]_[A-Za-z0-9]{36,}|github_pat_[A-Za-z0-9_]{50,})",
        ),
        ("a GitLab token", r"\bglpat-[A-Za-z0-9_\-]{20,}"),
        (
            "a Slack token",
            r"\bxox[abeoprs]-[0-9]{8,}-[A-Za-z0-9\-]{16,}",
        ),
        ("an AWS access key", r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b"),
        ("a Google API key", r"\bAIza[0-9A-Za-z_\-]{35}\b"),
        ("a Hugging Face token", r"\bhf_[A-Za-z0-9]{34,}\b"),
        ("an npm token", r"\bnpm_[A-Za-z0-9]{36}\b"),
        ("a Stripe key", r"\b[rs]k_live_[A-Za-z0-9]{20,}"),
        ("an age secret key", r"\bAGE-SECRET-KEY-1[0-9A-Z]{50,}"),
    ]
    .into_iter()
    .map(|(what, p)| (what, Regex::new(p).expect("a valid built-in pattern")))
    .collect()
});

/// What kind of credential is in `line`, if one is there beyond doubt.
/// Documentation's examples (`AKIAIOSFODNN7EXAMPLE`) are not.
pub fn credential(line: &str) -> Option<&'static str> {
    CREDENTIALS.iter().find_map(|(what, re)| {
        re.find_iter(line)
            .any(|m| {
                // `if (!s.startsWith("-----BEGIN PRIVATE KEY-----"))`
                // looks for a key, it is none.
                let only_header = m.as_str().starts_with("-----")
                    && line[m.end()..].starts_with(['"', '\'', '`']);
                !only_header && !is_placeholder(m.as_str())
            })
            .then_some(*what)
    })
}

/// Whether `text` has something in the shape of a key or token.
pub fn key_shaped(text: &str) -> bool {
    PATTERNS
        .iter()
        .any(|re| re.find_iter(text).any(|m| !is_placeholder(m.as_str())))
}

/// Whether a value only stands for a secret (`your-api-key-here`).
pub fn is_placeholder(value: &str) -> bool {
    let v = value.to_ascii_lowercase();
    [
        "example",
        "your-",
        "your_",
        "changeme",
        "change-me",
        "change_me",
        "placeholder",
        "xxxx",
        "....",
        "dummy",
        "fixture",
    ]
    .iter()
    .any(|p| v.contains(p))
        || v.chars().collect::<std::collections::BTreeSet<_>>().len() < 5
}

/// Redacts known secret values and credential-shaped text.
#[derive(Default, Clone)]
pub struct Redactor {
    secrets: Vec<SecretString>,
}

impl std::fmt::Debug for Redactor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Redactor({} secrets)", self.secrets.len())
    }
}

impl Redactor {
    pub fn new() -> Self {
        Self::default()
    }

    /// Also redact this exact value (a key the session uses). Values
    /// shorter than 6 characters are not secrets worth hiding (and would
    /// redact half of every text).
    pub fn add(&mut self, secret: &SecretString) {
        if secret.expose_secret().len() >= 6
            && !self
                .secrets
                .iter()
                .any(|s| s.expose_secret() == secret.expose_secret())
        {
            self.secrets
                .push(SecretString::from(secret.expose_secret().to_owned()));
        }
    }

    /// Only the session's own keys replaced (for what the user typed:
    /// their text is theirs, but the keys TermOS holds stay out of it).
    pub fn text_known(&self, s: &str) -> String {
        let mut out = s.to_owned();
        for secret in &self.secrets {
            let v = secret.expose_secret();
            if out.contains(v) {
                out = out.replace(v, MARK);
            }
        }
        out
    }

    pub fn text(&self, s: &str) -> String {
        self.masked(s, Text::Output)
    }

    /// For a command line.
    pub fn command(&self, s: &str) -> String {
        self.masked(s, Text::Command)
    }

    /// For a message, which may quote a command: like [`Redactor::text`],
    /// but plain words stay (`cannot save secrets: Permission denied`).
    pub fn notice(&self, s: &str) -> String {
        self.masked(s, Text::Notice)
    }

    fn masked(&self, s: &str, kind: Text) -> String {
        let mut out = self.text_known(s);
        for re in PATTERNS.iter() {
            if re.is_match(&out) {
                out = re.replace_all(&out, MARK).into_owned();
            }
        }
        // `$TOKEN` names a variable; nothing to hide.
        let plain = |v: &str| v.starts_with('$') || v == MARK;
        for re in IN_PLACE.iter() {
            if re.is_match(&out) {
                out = re
                    .replace_all(&out, |c: &regex::Captures<'_>| {
                        if plain(&c[2]) || PORT.is_match(&c[2]) {
                            c[0].to_owned()
                        } else {
                            format!("{}{MARK}{}", &c[1], &c[3])
                        }
                    })
                    .into_owned();
            }
        }
        // What an open sign-in goes on with: whoever has it can end it with an
        // account of their own.
        if SIGN_IN_VALUE.is_match(&out) {
            out = QUERY
                .replace_all(&out, |c: &regex::Captures<'_>| {
                    match is_of_a_sign_in(&c[0]) {
                        true => SIGN_IN_VALUE
                            .replace_all(&c[0], |v: &regex::Captures<'_>| {
                                format!("{}{MARK}", &v[1])
                            })
                            .into_owned(),
                        false => c[0].to_owned(),
                    }
                })
                .into_owned();
        }
        // `token-refresh: finished`, `api-token-svc: https://…`,
        // `auth_token::expiry`
        let said = |c: &regex::Captures<'_>| {
            kind == Text::Notice
                && !c[2].contains('=')
                && (is_word(&c[3]) || c[3].contains("://") || c[3].starts_with(':'))
        };
        // `docker run -u 1000:1000`
        let number = |v: &str| v.bytes().all(|b| b.is_ascii_digit());
        let user = |c: &regex::Captures<'_>| {
            if plain(&c[2]) || number(&c[2]) {
                c[0].to_owned()
            } else {
                format!("{}{MARK}", &c[1])
            }
        };
        if CURL.is_match(&out) {
            out = CURL
                .replace_all(&out, |c: &regex::Captures<'_>| {
                    CURL_USER.replace_all(&c[0], user).into_owned()
                })
                .into_owned();
        }
        if USER_LINE.is_match(&out) {
            out = USER_LINE.replace_all(&out, user).into_owned();
        }
        if PASS.is_match(&out) {
            out = PASS
                .replace_all(&out, |c: &regex::Captures<'_>| {
                    if plain(&c[3]) || is_code(&c[2], &c[3]) {
                        c[0].to_owned()
                    } else {
                        format!("{}{}{MARK}", &c[1], &c[2])
                    }
                })
                .into_owned();
        }
        if ASSIGNMENT.is_match(&out) {
            out = ASSIGNMENT
                .replace_all(&out, |c: &regex::Captures<'_>| {
                    // `token::tests::it_works` is a path.
                    let path = c[2].ends_with(':') && c[3].starts_with(':');
                    if plain(&c[3]) || said(c) || path {
                        c[0].to_owned()
                    } else {
                        format!("{}{}{MARK}", &c[1], &c[2])
                    }
                })
                .into_owned();
        }
        if FLAG.is_match(&out) {
            out = FLAG
                .replace_all(&out, |c: &regex::Captures<'_>| {
                    if plain(&c[4]) || (kind != Text::Command && is_word(&c[4])) {
                        c[0].to_owned()
                    } else {
                        format!("{}{}{}{MARK}", &c[1], &c[2], &c[3])
                    }
                })
                .into_owned();
        }
        out
    }

    /// Every string inside `v`, redacted. What is called `command` is one, and
    /// a list can be a program's arguments.
    pub fn value(&self, v: &Value) -> Value {
        match v {
            Value::String(s) => Value::String(self.text(s)),
            Value::Array(a) => Value::Array(self.arguments(a)),
            Value::Object(o) => {
                let masked = |(k, x): (&String, &Value)| match x {
                    Value::String(s) if k == "command" => Value::String(self.command(s)),
                    x => self.value(x),
                };
                Value::Object(o.iter().map(|e| (e.0.clone(), masked(e))).collect())
            }
            other => other.clone(),
        }
    }

    /// The one after `--password` is known by its place only.
    fn arguments(&self, all: &[Value]) -> Vec<Value> {
        let mut named = false;
        let mask = |v: &Value| {
            let text = v.as_str().unwrap_or_default();
            let is_secret = named && !text.is_empty() && !text.starts_with(['-', '$']);
            named = ONLY_OPTION.is_match(text);
            if is_secret {
                Value::from(MARK)
            } else {
                self.value(v)
            }
        };
        all.iter().map(mask).collect()
    }
}

/// The longest [`title`], in characters.
pub const TITLE: usize = 100;

/// Characters nobody sees, or that change how others are read: control
/// characters, writing directions, and those without a width.
pub fn unseen(c: char) -> bool {
    c.is_control()
        || matches!(c,
            '\u{ad}' | '\u{34f}' | '\u{61c}' | '\u{115f}' | '\u{1160}' | '\u{17b4}'
            | '\u{17b5}' | '\u{180b}'..='\u{180f}' | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{3164}'
            | '\u{fe00}'..='\u{fe0f}' | '\u{feff}' | '\u{ffa0}' | '\u{fff0}'..='\u{fffb}'
            | '\u{1bca0}'..='\u{1bca3}' | '\u{1d173}'..='\u{1d17a}'
            | '\u{e0000}'..='\u{e0fff}')
}

/// What a list shows for `text`: one line of at most [`TITLE`] characters,
/// with credentials masked and nothing in it that a terminal acts on or that
/// hides a part.
pub fn title(text: &str) -> String {
    // Enough that a credential the cut goes through is still known as one.
    const LOOKED_AT: usize = 1000;
    let mut line = String::new();
    let mut length = 0;
    for c in text.chars() {
        let c = if c.is_whitespace() { ' ' } else { c };
        if unseen(c) || (c == ' ' && (line.is_empty() || line.ends_with(' '))) {
            continue;
        }
        line.push(c);
        length += 1;
        if length == LOOKED_AT {
            break;
        }
    }
    // Rather too much than too little: a title is worth less than a password.
    let line = Redactor::new().text(line.trim_end());
    match line.char_indices().nth(TITLE) {
        None => line,
        Some(_) => {
            let cut: String = line.chars().take(TITLE - 1).collect();
            format!("{}…", cut.trim_end())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passwords_in_their_places_are_masked() {
        let m = Redactor::new();
        for (text, masked) in [
            (
                "connect to postgres://admin:S3cretPw99@db.example.org/prod",
                "connect to postgres://admin:[redacted]@db.example.org/prod",
            ),
            (
                "https://bob:hunter22x@git.example.org/repo",
                "https://bob:[redacted]@git.example.org/repo",
            ),
            (
                "Authorization: Basic dXNlcjpwYXNzd29yZDEyMw==",
                "Authorization: Basic [redacted]",
            ),
            (
                "https://x.example/authorize?state=aB3dE5gH7jK9mN1pQ2&client_id=termos&code=0123456789abcdef",
                "https://x.example/authorize?state=[redacted]&client_id=termos&code=[redacted]",
            ),
            (
                "back at http://localhost:7171/callback?code=0123456789abcdef&state=aB3dE5gH7jK9mN1pQ2.",
                "back at http://localhost:7171/callback?code=[redacted]&state=[redacted]",
            ),
            (
                "curl -s -u bob:hunter22x https://x",
                "curl -s -u bob:[redacted] https://x",
            ),
            ("export DB_PASS=hunter22x", "export DB_PASS=[redacted]"),
            ("passphrase: hunter22x", "passphrase: [redacted]"),
            (
                "curl https://x -d '{\n \"a\": 1\n}' -u \\\n admin:hunter22x",
                "curl https://x -d '{\n \"a\": 1\n}' -u \\\n admin:[redacted]",
            ),
            (
                "postgres://admin:pa(ss,w0rd;1@host and mysql://al:p#ssw?rd99@host",
                "postgres://admin:[redacted]@host and mysql://al:[redacted]@host",
            ),
            ("DB_PASS=hun(ter<22x", "DB_PASS=[redacted]"),
            ("DB_PASS2=hunter22x", "DB_PASS2=[redacted]"),
            ("DB_PASS_PROD=hunter", "DB_PASS_PROD=[redacted]"),
            ("db_pass: hunter22x", "db_pass: [redacted]"),
            ("db-pwd: \"hunter22x\"", "db-pwd: \"[redacted]\""),
            (
                "postgres://admin:P@ssw0rd99@db.example.org/prod",
                "postgres://admin:[redacted]@db.example.org/prod",
            ),
            (
                "curl -sSu bob:hunter22x --proxy-user al:hunter33x https://x",
                "curl -sSu bob:[redacted] --proxy-user al:[redacted] https://x",
            ),
            (
                "curl -X POST \\\n  -u \"admin:hunter22x\" \\\n  http://127.0.0.1:9/x",
                "curl -X POST \\\n  -u \"admin:[redacted]\" \\\n  http://127.0.0.1:9/x",
            ),
            (
                "  --user admin:hunter22x \\",
                "  --user admin:[redacted] \\",
            ),
            (
                "jwt eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0In0.c2lnbmF0dXJl",
                "jwt [redacted]",
            ),
        ] {
            assert_eq!(m.text(text), masked);
        }
        for plain in [
            "https://example.org:8080/a@b",
            "git@github.com:owner/repo.git",
            "postgres://$USER:$PASSWORD@db/prod",
            "docker run -u 1000:1000 image",
            "uses basic authentication here",
            "bypass=nothing-to-see",
            "12 tests pass: 123456 checks",
            r#"{"url":"http://localhost:3000","email":"me@example.org","n":1}"#,
            r#"{"registry":"http://localhost:4873","needs":{"@scope/ui":"1"}}"#,
            "http://localhost:3000,bob@example.org,active",
            "http://localhost:3000?next=me@example.org",
            "https://github.com/o/r/issues?state=open&code=de",
            // Else the difference between the two is gone.
            "Expected: \"/orders?state=awaiting_confirmation\", received: \"/orders?state=waiting-for-customer\"",
            "goto('/login?code=invalid_credentials_error&page=2')",
            "<a href=\"http://localhost:3000\">me@example.org</a>",
            "http://localhost:3000/@fs/x",
            "http://[::1]:3000/x@y",
            "test optimizer::inline_pass::tests::it_inlines ... FAILED",
            "test token::tests::they_are_read ... ok",
            "checks_passed=1048576",
            "ssl-passthrough: \"enabled\"",
            "let render_pass = encoder.begin_render_pass(&desc);",
            "let last_pass = other_pass;",
            "let render_pass = self.shadow_pass;",
            "render_pass: &RenderPass,",
            "first_pass: shadows are too dark",
            "by_pass_cache: enabled",
            r#"{"homepage":"https://example.org","email":"alice@example.org"}"#,
            "name,https://example.org,mail:alice@example.org",
            "<a href=\"https://example.org\">mailto:alice@example.org</a>",
            "docker run \\\n  -u 1000:1000 \\\n  image",
        ] {
            assert_eq!(m.text(plain), plain);
        }
    }

    #[test]
    fn only_real_credentials_stop_a_commit() {
        let made = |prefix: &str, n: usize| {
            let body: String = "aB3dE5gH7jK9mN1pQ2rS4tU6vW8xY0z"
                .chars()
                .cycle()
                .take(n)
                .collect();
            format!("let k = \"{prefix}{body}\";")
        };
        for (line, what) in [
            (made("sk-ant-api03-", 90), "an Anthropic key"),
            (made("sk-proj-", 48), "an OpenAI key"),
            (made("ghp_", 36), "a GitHub token"),
            (made("glpat-", 20), "a GitLab token"),
            (made("hf_", 34), "a Hugging Face token"),
            (made("npm_", 36), "an npm token"),
            (made("sk_live_", 24), "a Stripe key"),
            (
                made("AGE-SECRET-KEY-1", 58).to_uppercase(),
                "an age secret key",
            ),
            (
                format!("id: ASIA{}", "Q3EGTX5M7PLKJW2N"),
                "an AWS access key",
            ),
            (
                "-----BEGIN PGP PRIVATE KEY BLOCK-----".into(),
                "a private key",
            ),
            (
                format!("sk-{0}T3BlbkFJ{0}", "aB3dE5gH7jK9mN1pQ2rS"),
                "an OpenAI key",
            ),
            (
                r#"k = "-----BEGIN PRIVATE KEY-----\nMIIE""#.into(),
                "a private key",
            ),
            ("id: AKIAQ3EGTX5M7PLKJW2N".into(), "an AWS access key"),
            ("-----BEGIN PRIVATE KEY-----".into(), "a private key"),
            (
                "-----BEGIN OPENSSH PRIVATE KEY-----".into(),
                "a private key",
            ),
        ] {
            assert_eq!(credential(&line), Some(what), "{line}");
            // What stops a commit is masked in outputs too.
            assert!(Redactor::new().text(&line).contains(MARK), "{line}");
        }
        for line in [
            "let token = parse_token(input)?;",
            "password: String,",
            ".sk-circle-fade-in-animation-delay { }",
            "aws_access_key_id = AKIAIOSFODNN7EXAMPLE",
            "OPENAI_API_KEY=sk-proj-your-api-key-goes-here-and-it-is-long-enough",
            "ghp_xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx",
            "-----BEGIN PUBLIC KEY-----",
            r#"if (!text.startsWith("-----BEGIN PRIVATE KEY-----")) {"#,
        ] {
            assert_eq!(credential(line), None, "{line}");
        }
    }

    #[test]
    fn known_values_and_shapes() {
        let mut r = Redactor::new();
        r.add(&SecretString::from("plain-looking-canary".to_owned()));
        assert_eq!(r.text("key=plain-looking-canary!"), "key=[redacted]!");
        assert_eq!(
            r.text("curl -H 'Authorization: Bearer abcdefghijklmnopqrstuvwxyz0123'"),
            "curl -H 'Authorization: [redacted]'"
        );
        assert_eq!(
            r.text("export OPENAI_API_KEY=sk-proj-abcdefghijklmnop1234"),
            "export OPENAI_API_KEY=[redacted]"
        );
        assert_eq!(r.text("password: hunter22x"), "password: [redacted]");
        assert_eq!(r.text("token=$GITHUB_TOKEN"), "token=$GITHUB_TOKEN");
        assert_eq!(
            r.text("vllm --api-key 'abc123def' --max-tokens 128000"),
            "vllm --api-key '[redacted]' --max-tokens 128000"
        );
        for same in ["x --token --verbose", "x --api-key-env MY_KEY_NAME"] {
            assert_eq!(r.text(same), same);
        }
        // What programs say about such an option is no secret.
        for same in [
            "error: the argument --token requires a value",
            "  --password          Password used to connect",
            "  --api-key <KEY>     Your key",
            "note: --password without a value prompts for it",
            "warning: the --token option is deprecated",
            "  --token\nsecond line",
        ] {
            assert_eq!(r.text(same), same);
            assert_eq!(r.notice(same), same);
        }
        assert_eq!(
            r.command("mysql --password swordfish"),
            "mysql --password [redacted]"
        );
        for (said, shown) in [
            (
                "Allow: curl -H \"X-Api-Key: Zq81kfPw02xx77\" ?",
                "Allow: curl -H \"X-Api-Key: [redacted]\" ?",
            ),
            (
                "{\"password\": \"hunter22x\"}",
                "{\"password\": \"[redacted]\"}",
            ),
        ] {
            assert_eq!(r.notice(said), shown);
        }
        // Words stay words in a sentence.
        for same in [
            "token-refresh: finished, all green",
            "cannot save secrets: Permission denied",
            "test auth_token::expiry failed",
            "deployed api-token-svc: https://ci/run/42",
        ] {
            assert_eq!(r.notice(same), same);
        }
        assert_eq!(
            r.notice("Allow shell: mysql --password=hunter2hunter2 ?"),
            "Allow shell: mysql --password=[redacted] ?"
        );
        assert_eq!(
            r.text("ordinary text, nothing secret"),
            "ordinary text, nothing secret"
        );
        let pem =
            "-----BEGIN OPENSSH PRIVATE KEY-----\nAAAA\n-----END OPENSSH PRIVATE KEY-----\nrest";
        assert_eq!(r.text(pem), "[redacted]\nrest");
        let v = r.value(&serde_json::json!({"command": "echo plain-looking-canary", "n": 3}));
        assert_eq!(v, serde_json::json!({"command": "echo [redacted]", "n": 3}));
        // One argument for each.
        for (args, masked) in [
            (
                r#"["mysql","--password","sword fish","-v"]"#,
                r#"["mysql","--password","[redacted]","-v"]"#,
            ),
            (
                r#"["x","--token","$MY_TOKEN","--api-key","--quiet"]"#,
                r#"["x","--token","$MY_TOKEN","--api-key","--quiet"]"#,
            ),
            (
                r#"["see --password","printed"]"#,
                r#"["see --password","printed"]"#,
            ),
        ] {
            let args: Value = serde_json::from_str(args).expect("json");
            assert_eq!(r.value(&args).to_string(), masked);
        }
        assert_eq!(
            r.text(r#"["mysql", "--password", "hunter22x"] and '--token' 'abc123def'"#),
            r#"["mysql", "--password", "[redacted]"] and '--token' '[redacted]'"#
        );
        let run = serde_json::json!({"command": "mysql --password swordfish"});
        assert_eq!(r.value(&run)["command"], "mysql --password [redacted]");
        assert!(!format!("{r:?}").contains("canary"));
    }

    #[test]
    fn a_title_shows_no_secret_and_hides_nothing() {
        let key = format!("ghp_{}", "a1B2c3D4".repeat(5));
        let long = "word ".repeat(1000);
        let masked = title(&format!("use {key} to push"));
        assert_eq!(masked, "use [redacted] to push");
        assert!(!title(&format!("{}{key}", "é ".repeat(48))).contains("ghp_a1"));
        assert_eq!(title("one\r\n\ttwo   three"), "one two three");
        assert_eq!(title("a\u{202e}b\u{200b}c\u{1b}[31md\u{7}"), "abc[31md");
        assert_eq!(title("\u{200b} \u{feff}"), "");
        assert_eq!(title(&long).chars().count(), TITLE);
        assert!(title(&long).ends_with("word…"));
        assert_eq!(title(&"é".repeat(100)), "é".repeat(100));
    }
}
