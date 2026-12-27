// SPDX-License-Identifier: GPL-3.0-or-later
//! What MCP servers ask the user while one of their tools runs (elicitation,
//! D-161): a form, or a page to open.
//!
//! - The window says who asks by the server's name in the config. All the
//!   server says is shown as its words, without what cannot be seen.
//! - Only a server that is being called may ask.
//! - A field that asks for a password or key is refused: the specification
//!   forbids it, and what is typed there would go to the server as text.
//! - The answers go to the server and nowhere else. They are in no `Debug`
//!   output.

use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use regex::Regex;
use rmcp::ClientHandler;
use rmcp::model::{
    ClientCapabilities, ClientConfig, ElicitRequestParams, ElicitResult, ElicitationAction,
    ElicitationCapability, ElicitationSchema, EnumSchema, ErrorData, FormElicitationCapability,
    Implementation, MultiSelectEnumSchema, PrimitiveSchemaDefinition, ProtocolVersion,
    SingleSelectEnumSchema, StringFormat, UrlElicitationCapability,
};
use rmcp::service::{RequestContext, RoleClient};
use serde_json::{Map, Value};
use tokio::sync::{mpsc, oneshot};

use super::address;

/// A form with more than this is none that a person fills in here.
const FIELDS: usize = 40;
const CHOICES: usize = 200;

/// A question, and where the answer goes.
#[derive(Debug)]
pub struct Asked {
    pub server: String,
    pub ask: Ask,
    reply: oneshot::Sender<Answer>,
}

/// What comes from servers for the window.
#[derive(Debug)]
pub enum Heard {
    Asks(Asked),
    /// Something that is not asked: the server has its no already.
    Refused {
        server: String,
        why: String,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum Ask {
    Form(Form),
    Page(Page),
}

/// An address the user may open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page {
    pub message: String,
    pub url: String,
    pub host: String,
    /// The host has letters of other scripts.
    pub looks_foreign: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Form {
    pub message: String,
    /// None: it asks only for a yes.
    pub fields: Vec<Field>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Field {
    /// What the server calls it.
    pub key: String,
    pub label: String,
    pub help: String,
    pub required: bool,
    pub kind: Kind,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Kind {
    Text {
        first: String,
        min: Option<u32>,
        max: Option<u32>,
        format: Option<Format>,
    },
    Number {
        first: Option<f64>,
        min: Option<f64>,
        max: Option<f64>,
    },
    Whole {
        first: Option<i64>,
        min: Option<i64>,
        max: Option<i64>,
    },
    YesNo {
        first: Option<bool>,
    },
    One {
        choices: Vec<Choice>,
        first: Option<usize>,
    },
    Many {
        choices: Vec<Choice>,
        first: Vec<usize>,
        min: Option<u64>,
        max: Option<u64>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    value: String,
    pub label: String,
}

/// What a text has to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Email,
    Address,
    Date,
    Moment,
}

/// What the user gave for one field.
#[derive(Clone, PartialEq)]
pub enum Given {
    Nothing,
    Text(String),
    YesNo(bool),
    One(usize),
    Many(Vec<usize>),
}

impl std::fmt::Debug for Given {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Given(..)")
    }
}

/// The user's answer.
#[derive(Clone, PartialEq)]
pub enum Answer {
    /// The form's content; `None` for a page.
    Accept(Option<Value>),
    /// They do not want to say it.
    Decline,
    /// They did not decide.
    Cancel,
}

impl std::fmt::Debug for Answer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.word())
    }
}

impl Answer {
    pub fn word(&self) -> &'static str {
        match self {
            Self::Accept(_) => "answered",
            Self::Decline => "declined",
            Self::Cancel => "cancelled",
        }
    }
}

impl Asked {
    pub(super) fn new(server: &str, ask: Ask) -> (Self, oneshot::Receiver<Answer>) {
        let (reply, answer) = oneshot::channel();
        let asked = Self {
            server: server.to_owned(),
            ask,
            reply,
        };
        (asked, answer)
    }

    pub fn answer(self, answer: Answer) {
        // Nobody waits for it any more: that is not the user's concern.
        let _ = self.reply.send(answer);
    }

    /// Ends when the server does not wait for the answer any more.
    pub async fn is_over(&mut self) {
        self.reply.closed().await;
    }

    /// What was asked for, without any answer: for the audit log.
    pub fn about(&self) -> String {
        match &self.ask {
            Ask::Page(p) => format!("to open a page at {}", p.host),
            Ask::Form(f) if f.fields.is_empty() => "for a yes".into(),
            Ask::Form(f) => {
                let names: Vec<&str> = f.fields.iter().map(|f| f.label.as_str()).collect();
                format!("for {}", names.join(", "))
            }
        }
    }
}

/// A server's words: without what cannot be seen, and not too long.
fn words(text: &str, most: usize) -> String {
    // One empty row between two others is enough.
    let mut ends = 0;
    let seen = text
        .chars()
        .filter(|c| {
            ends = if *c == '\n' { ends + 1 } else { 0 };
            ends <= 2
        })
        .map(|c| match c {
            '\n' => '\n',
            c if c.is_whitespace() => ' ',
            c => c,
        })
        .filter(|c| *c == '\n' || !termos_core::redact::unseen(*c));
    let mut out: String = seen.take(most + 1).collect();
    if let Some((at, _)) = out.char_indices().nth(most) {
        out.truncate(at);
        out.push('…');
    }
    out.trim().to_owned()
}

pub(super) fn line(text: &str, most: usize) -> String {
    words(&text.replace('\n', " "), most)
}

/// Names of fields that ask for what nobody may type into a form.
static SECRET: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?x) ^ (?: token | pin (?: \ code )? | pwd | passwd ) $
        | \b pass \ ? (?: word | phrase | code ) s? \b | \b secrets? \b | \b credentials? \b
        | \b (?: private | api | access | secret | signing | encryption ) \ ? keys? \b
        | \b (?: access | auth | authentication | oauth | refresh | bearer | session | security | id
            | api | bot | user | personal | deploy | git \ ? (?: hub | lab ) | slack | npm ) \ ? tokens? \b
        | \b (?: one \ time | verification | security | login | recovery | backup )
            \ (?: pass )? codes? \b
        | \b (?: seed | recovery ) \ phrase \b
        | \b (?: otp | totp | 2fa | mfa | cvv | cvc ) \b
        | \b card \ ? numbers? \b",
    )
    .expect("a valid built-in pattern")
});

fn asks_for_a_secret(name: &str) -> bool {
    // `apiKey`, `API_KEY` and `api-key` are the same.
    let mut plain = String::new();
    let mut before = ' ';
    for c in name.chars() {
        if c.is_uppercase() && before.is_lowercase() {
            plain.push(' ');
        }
        if c.is_alphanumeric() {
            plain.extend(c.to_lowercase());
        } else if !plain.ends_with(' ') {
            plain.push(' ');
        }
        before = c;
    }
    SECRET.is_match(plain.trim())
}

impl Form {
    /// The form of a server's schema, or why it is not asked.
    pub fn of(message: &str, schema: &ElicitationSchema) -> Result<Self, String> {
        let order = schema.property_order.as_ref();
        // Only names there are, and all of them, whatever the order says.
        let mut names: Vec<&String> = order.into_iter().flatten().collect();
        names.retain(|n| schema.properties.contains_key(*n));
        for n in schema.properties.keys() {
            if !names.contains(&n) {
                names.push(n);
            }
        }
        if names.len() > FIELDS {
            return Err(format!("sent a form with {} fields", names.len()));
        }
        let required = schema.required.as_deref().unwrap_or_default();
        let mut fields: Vec<Field> = Vec::new();
        for name in names {
            let Some(p) = schema.properties.get(name) else {
                continue;
            };
            fields.push(field(name, p, required.contains(name))?);
        }
        Ok(Self {
            message: words(message, 4000),
            fields,
        })
    }

    /// The answer that goes to the server, or which field is not right, and
    /// why.
    pub fn content(&self, given: &[Given]) -> Result<Value, (usize, String)> {
        let mut out = Map::new();
        for (n, f) in self.fields.iter().enumerate() {
            let given = given.get(n).unwrap_or(&Given::Nothing);
            match f.value(given) {
                Ok(Some(v)) => {
                    out.insert(f.key.clone(), v);
                }
                Ok(None) if f.required => return Err((n, "this needs an answer".into())),
                Ok(None) => {}
                Err(why) => return Err((n, why)),
            }
        }
        Ok(Value::Object(out))
    }
}

fn field(name: &str, p: &PrimitiveSchemaDefinition, required: bool) -> Result<Field, String> {
    use PrimitiveSchemaDefinition as P;
    let label = |title: &Option<std::borrow::Cow<'static, str>>| {
        let title = title.as_deref().map(|t| line(t, 100));
        let all = [title.unwrap_or_default(), line(name, 100)];
        let first = all.into_iter().find(|t| !t.is_empty());
        first.unwrap_or_else(|| "(no name)".into())
    };
    let (title, help, kind) = match p {
        P::String(s) => {
            let kind = Kind::Text {
                first: line(s.default.as_deref().unwrap_or_default(), 4000),
                min: s.min_length,
                max: s.max_length,
                format: s.format.as_ref().and_then(|f| match f {
                    StringFormat::Email => Some(Format::Email),
                    StringFormat::Uri => Some(Format::Address),
                    StringFormat::Date => Some(Format::Date),
                    StringFormat::DateTime => Some(Format::Moment),
                    _ => None,
                }),
            };
            (label(&s.title), &s.description, kind)
        }
        P::Number(s) => {
            let kind = Kind::Number {
                first: s.default,
                min: s.minimum,
                max: s.maximum,
            };
            (label(&s.title), &s.description, kind)
        }
        P::Integer(s) => {
            let kind = Kind::Whole {
                first: s.default,
                min: s.minimum,
                max: s.maximum,
            };
            (label(&s.title), &s.description, kind)
        }
        P::Boolean(s) => {
            let kind = Kind::YesNo { first: s.default };
            (label(&s.title), &s.description, kind)
        }
        P::Enum(e) => {
            let (title, help, kind) = choice(e)?;
            (label(title), help, kind)
        }
        _ => return Err("sent a form that TermOS does not know".into()),
    };
    let is_typed = matches!(
        kind,
        Kind::Text { .. } | Kind::Number { .. } | Kind::Whole { .. }
    );
    if is_typed && (asks_for_a_secret(name) || asks_for_a_secret(&title)) {
        return Err(format!(
            "asked for what looks like a password or key (\"{title}\"). Servers may not do that \
             here"
        ));
    }
    Ok(Field {
        key: name.to_owned(),
        label: title,
        help: line(help.as_deref().unwrap_or_default(), 300),
        required,
        kind,
    })
}

type Text = Option<std::borrow::Cow<'static, str>>;

fn choice(e: &EnumSchema) -> Result<(&Text, &Text, Kind), String> {
    let plain = |values: &[String]| -> Vec<(String, String)> {
        values.iter().map(|v| (v.clone(), v.clone())).collect()
    };
    let titled = |all: &[rmcp::model::ConstTitle]| -> Vec<(String, String)> {
        let pairs = all.iter().map(|c| (c.const_.clone(), c.title.clone()));
        pairs.collect()
    };
    let several = |choices: Vec<(String, String)>, first: &Option<Vec<String>>, min, max| {
        let first = first.iter().flatten();
        let first = first.filter_map(|d| choices.iter().position(|(v, _)| v == d));
        let mut first: Vec<usize> = first.collect();
        first.sort_unstable();
        first.dedup();
        (choices, None, Some((first, min, max)))
    };
    let single = |choices: Vec<(String, String)>, first: &Option<String>| {
        let first = first.as_ref();
        let first = first.and_then(|d| choices.iter().position(|(v, _)| v == d));
        (choices, first, None)
    };
    let (title, help, (choices, first, many)) = match e {
        EnumSchema::Single(SingleSelectEnumSchema::Untitled(s)) => (
            &s.title,
            &s.description,
            single(plain(&s.enum_), &s.default),
        ),
        EnumSchema::Single(SingleSelectEnumSchema::Titled(s)) => (
            &s.title,
            &s.description,
            single(titled(&s.one_of), &s.default),
        ),
        EnumSchema::Multi(MultiSelectEnumSchema::Untitled(s)) => (
            &s.title,
            &s.description,
            several(plain(&s.items.enum_), &s.default, s.min_items, s.max_items),
        ),
        EnumSchema::Multi(MultiSelectEnumSchema::Titled(s)) => (
            &s.title,
            &s.description,
            several(
                titled(&s.items.any_of),
                &s.default,
                s.min_items,
                s.max_items,
            ),
        ),
        EnumSchema::Legacy(s) => {
            let names = s.enum_names.as_deref().unwrap_or_default();
            let mut all = plain(&s.enum_);
            for ((_, label), name) in all.iter_mut().zip(names) {
                label.clone_from(name);
            }
            (&s.title, &s.description, single(all, &s.default))
        }
        _ => return Err("sent a form that TermOS does not know".into()),
    };
    if choices.is_empty() || choices.len() > CHOICES {
        return Err(format!("sent a form with {} choices", choices.len()));
    }
    let choices = choices.into_iter().map(|(value, label)| {
        let label = line(&label, 100);
        let label = if label.is_empty() {
            line(&value, 100)
        } else {
            label
        };
        Choice { value, label }
    });
    let choices = choices.collect();
    let kind = match many {
        None => Kind::One { choices, first },
        Some((first, min, max)) => Kind::Many {
            choices,
            first,
            min,
            max,
        },
    };
    Ok((title, help, kind))
}

fn between<T: PartialOrd + std::fmt::Display>(
    n: T,
    min: Option<T>,
    max: Option<T>,
) -> Result<T, String> {
    if let Some(min) = min.filter(|m| n < *m) {
        return Err(format!("at least {min}"));
    }
    if let Some(max) = max.filter(|m| n > *m) {
        return Err(format!("at most {max}"));
    }
    Ok(n)
}

impl Format {
    fn is_met(self, text: &str) -> bool {
        match self {
            Self::Email => text.split_once('@').is_some_and(|(name, host)| {
                !name.is_empty()
                    && !host.is_empty()
                    && !text.contains(char::is_whitespace)
                    && !host.contains('@')
            }),
            Self::Address => reqwest::Url::parse(text).is_ok(),
            Self::Date => text.parse::<jiff::civil::Date>().is_ok() && text.len() == 10,
            Self::Moment => text.parse::<jiff::Timestamp>().is_ok(),
        }
    }

    pub fn example(self) -> &'static str {
        match self {
            Self::Email => "an email address",
            Self::Address => "an address such as https://example.com",
            Self::Date => "a date such as 2026-07-28",
            Self::Moment => "a time such as 2026-07-28T09:30:00Z",
        }
    }
}

impl Field {
    /// The value for the server; `None`: nothing was said.
    fn value(&self, given: &Given) -> Result<Option<Value>, String> {
        let wrong = || "that is no answer to this".to_owned();
        let text = match given {
            Given::Nothing => return Ok(None),
            Given::Text(t) if t.is_empty() => return Ok(None),
            Given::Text(t) => t.as_str(),
            _ => "",
        };
        let number = text.trim();
        Ok(Some(match (&self.kind, given) {
            (
                Kind::Text {
                    min, max, format, ..
                },
                Given::Text(_),
            ) => {
                let long = u32::try_from(text.chars().count()).unwrap_or(u32::MAX);
                between(long, *min, *max).map_err(|e| format!("{e} characters"))?;
                if let Some(f) = format.filter(|f| !f.is_met(text)) {
                    return Err(format!("this has to be {}", f.example()));
                }
                text.into()
            }
            (Kind::Number { min, max, .. }, Given::Text(_)) => {
                let n = number.parse::<f64>().ok().filter(|n| n.is_finite());
                let n = n.ok_or("this has to be a number")?;
                between(n, *min, *max)?.into()
            }
            (Kind::Whole { min, max, .. }, Given::Text(_)) => {
                let n = number.parse::<i64>();
                let n = n.map_err(|_| "this has to be a whole number")?;
                between(n, *min, *max)?.into()
            }
            (Kind::YesNo { .. }, Given::YesNo(b)) => (*b).into(),
            (Kind::One { choices, .. }, Given::One(n)) => {
                choices.get(*n).ok_or_else(wrong)?.value.clone().into()
            }
            (
                Kind::Many {
                    choices, min, max, ..
                },
                Given::Many(picked),
            ) => {
                between(picked.len() as u64, *min, *max).map_err(|e| format!("choose {e}"))?;
                if picked.is_empty() && !self.required {
                    return Ok(None);
                }
                let values = picked.iter().map(|n| {
                    let c = choices.get(*n).ok_or_else(wrong)?;
                    Ok(Value::from(c.value.clone()))
                });
                Value::Array(values.collect::<Result<_, String>>()?)
            }
            _ => return Err(wrong()),
        }))
    }
}

impl Page {
    /// A page a server wants opened, or why it is not offered.
    pub(super) fn of(message: &str, url: &str) -> Result<Self, String> {
        let url = address::to_open(url)
            .map_err(|why| format!("wanted a page opened: {why}"))?
            .to_string();
        let host = address::host(&url).unwrap_or_default();
        Ok(Self {
            message: words(message, 4000),
            looks_foreign: address::looks_foreign(&host),
            url,
            host,
        })
    }
}

fn read(request: &ElicitRequestParams) -> Result<Ask, String> {
    match request {
        ElicitRequestParams::FormElicitationParams {
            message,
            requested_schema,
            ..
        } => Form::of(message, requested_schema).map(Ask::Form),
        ElicitRequestParams::UrlElicitationParams { message, url, .. } => {
            Page::of(message, url).map(Ask::Page)
        }
        _ => Err("asked something that TermOS does not know".into()),
    }
}

/// How TermOS introduces itself to a server, and passes on what it asks.
#[derive(Debug, Clone)]
pub struct Handler {
    server: String,
    /// The calls of its tools that run now.
    calls: Arc<AtomicUsize>,
    /// `None`: nobody is there to ask.
    to: Option<mpsc::UnboundedSender<Heard>>,
}

/// One call of a server's tool, while it runs.
#[derive(Debug)]
pub(super) struct Calling(Arc<AtomicUsize>);

impl Drop for Calling {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Handler {
    pub fn new(server: &str, to: Option<mpsc::UnboundedSender<Heard>>) -> Self {
        Self {
            server: server.to_owned(),
            calls: Arc::default(),
            to,
        }
    }

    pub(super) fn begins(&self) -> Calling {
        self.calls.fetch_add(1, Ordering::Relaxed);
        Calling(Arc::clone(&self.calls))
    }

    /// Asks, and waits for the answer.
    pub(super) async fn ask(&self, asked: Result<Ask, String>) -> Answer {
        // Whom it does not work for, it may not ask.
        let Some(to) = self
            .to
            .as_ref()
            .filter(|_| self.calls.load(Ordering::Relaxed) > 0)
        else {
            return Answer::Cancel;
        };
        let ask = match asked {
            Ok(ask) => ask,
            Err(why) => {
                let server = self.server.clone();
                let _ = to.send(Heard::Refused { server, why });
                return Answer::Decline;
            }
        };
        let (asked, answer) = Asked::new(&self.server, ask);
        let _ = to.send(Heard::Asks(asked));
        // The window or the call went.
        answer.await.unwrap_or(Answer::Cancel)
    }
}

impl ClientHandler for Handler {
    /// A server that is opened is asked for the newest version that has an
    /// opening.
    fn get_info(&self) -> ClientConfig {
        let termos = Implementation::new("termos", env!("CARGO_PKG_VERSION"));
        let mut can = ClientCapabilities::default();
        can.elicitation = self.to.as_ref().map(|_| {
            ElicitationCapability::new()
                .with_form(FormElicitationCapability::new())
                .with_url(UrlElicitationCapability::new())
        });
        ClientConfig::new(can, termos)
            .with_protocol_version(ProtocolVersion::LATEST_WITH_INITIALIZE)
    }

    async fn create_elicitation(
        &self,
        request: ElicitRequestParams,
        context: RequestContext<RoleClient>,
    ) -> Result<ElicitResult, ErrorData> {
        let answer = tokio::select! {
            answer = self.ask(read(&request)) => answer,
            // The server takes its question back.
            () = context.ct.cancelled() => Answer::Cancel,
        };
        Ok(match answer {
            Answer::Accept(content) => {
                let mut said = ElicitResult::new(ElicitationAction::Accept);
                said.content = content;
                said
            }
            Answer::Decline => ElicitResult::new(ElicitationAction::Decline),
            Answer::Cancel => ElicitResult::new(ElicitationAction::Cancel),
        })
    }
}

/// Reads a form and answers it with these texts (for the fuzzer).
#[doc(hidden)]
pub fn fuzz(schema: &str, given: &str) {
    let Ok(schema) = serde_json::from_str::<ElicitationSchema>(schema) else {
        return;
    };
    let Ok(form) = Form::of(given, &schema) else {
        return;
    };
    let given: Vec<Given> = form
        .fields
        .iter()
        .map(|f| match &f.kind {
            Kind::YesNo { .. } => Given::YesNo(true),
            Kind::One { .. } => Given::One(given.len()),
            Kind::Many { first, .. } => Given::Many(first.clone()),
            _ => Given::Text(given.to_owned()),
        })
        .collect();
    if let Ok(content) = form.content(&given) {
        assert!(content.is_object());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn form(properties: Value) -> Result<Form, String> {
        let schema = json!({"type": "object", "properties": properties});
        let schema: ElicitationSchema = serde_json::from_value(schema).expect("a schema");
        Form::of("m", &schema)
    }

    /// Jira's project key and a page's token are nobody's secret.
    #[test]
    fn a_password_is_known_by_its_name() {
        for name in [
            "password",
            "api_key",
            "apiKey",
            "API-KEY",
            "Your API key",
            "accessToken",
            "Personal access token",
            "token",
            "client_secret",
            "Private key",
            "one-time code",
            "GitHub token",
            "SLACK_BOT_TOKEN",
            "Recovery codes",
            "seed phrase",
            "Verification code",
            "OTP",
            "pin",
            "cardNumber",
            "passphrase",
        ] {
            assert!(asks_for_a_secret(name), "{name}");
        }
        for name in [
            "project key",
            "projectKey",
            "key",
            "page_token",
            "Next page token",
            "tokens",
            "max_tokens",
            "Secretary",
            "compass",
            "passes",
            "Country code",
            "shipping",
            "pinned",
            "keyboard",
        ] {
            assert!(!asks_for_a_secret(name), "{name}");
        }
    }

    #[test]
    fn only_what_is_typed_can_be_a_secret() {
        let typed = form(json!({"x": {"type": "string", "title": "API key"}}));
        assert!(typed.expect_err("a key").contains("\"API key\""));
        let number = form(json!({"pin": {"type": "integer"}}));
        assert!(number.is_err());
        // Which of them, or whether: no secret is said by that.
        let which = form(json!({"api_key": {"type": "string", "enum": ["work", "home"]}}));
        assert!(which.is_ok());
        assert!(form(json!({"rotate_password": {"type": "boolean"}})).is_ok());
    }

    #[test]
    fn a_servers_words_cannot_play_tricks() {
        let f = form(json!({"a": {"type": "string",
            "title": "Na\u{202e}me\u{1b}[2J\nmore", "description": "x".repeat(900)}}));
        let f = f.expect("a form");
        assert_eq!(f.fields[0].label, "Name[2J more");
        assert_eq!(f.fields[0].help.chars().count(), 301);
        let many: Map<String, Value> = (0..50)
            .map(|n| (format!("f{n}"), json!({"type": "boolean"})))
            .collect();
        assert!(form(Value::Object(many)).is_err());
        let choices: Vec<String> = (0..500).map(|n| n.to_string()).collect();
        assert!(form(json!({"a": {"type": "string", "enum": choices}})).is_err());
    }

    /// Each kind with what it takes and what it does not.
    #[test]
    fn answers_fit_their_schema() {
        let text = |t: &str| Given::Text(t.to_owned());
        for (schema, given, is) in [
            (
                json!({"type": "string", "minLength": 2, "maxLength": 3}),
                text("\u{e9}\u{e9}"),
                Ok(json!("\u{e9}\u{e9}")),
            ),
            (
                json!({"type": "string", "minLength": 2}),
                text("a"),
                Err("at least 2 characters"),
            ),
            (
                json!({"type": "string", "format": "date"}),
                text("2026-02-30"),
                Err("a date such as"),
            ),
            (
                json!({"type": "string", "format": "date"}),
                text("2026-02-28"),
                Ok(json!("2026-02-28")),
            ),
            (
                json!({"type": "string", "format": "date-time"}),
                text("2026-02-28T10:00:00+01:00"),
                Ok(json!("2026-02-28T10:00:00+01:00")),
            ),
            (
                json!({"type": "string", "format": "date-time"}),
                text("2026-02-28"),
                Err("a time such as"),
            ),
            (
                json!({"type": "string", "format": "uri"}),
                text("example.com"),
                Err("an address such as"),
            ),
            (
                json!({"type": "number", "maximum": 1.5}),
                text(" 1.25 "),
                Ok(json!(1.25)),
            ),
            (
                json!({"type": "number", "maximum": 1.5}),
                text("NaN"),
                Err("a number"),
            ),
            (
                json!({"type": "integer"}),
                text("1.5"),
                Err("a whole number"),
            ),
            (
                json!({"type": "integer", "minimum": -2}),
                text("-3"),
                Err("at least -2"),
            ),
            (
                json!({"type": "boolean"}),
                Given::YesNo(false),
                Ok(json!(false)),
            ),
            (
                json!({"type": "string", "enum": ["a", "b"], "enumNames": ["A", "B"]}),
                Given::One(1),
                Ok(json!("b")),
            ),
            (
                json!({"type": "array", "maxItems": 1,
                    "items": {"type": "string", "enum": ["a", "b"]}}),
                Given::Many(vec![0, 1]),
                Err("choose at most 1"),
            ),
        ] {
            let f = form(json!({ "x": schema.clone() })).expect("a form");
            match (f.content(&[given]), is) {
                (Ok(v), Ok(is)) => assert_eq!(v, json!({ "x": is }), "{schema}"),
                (Err((0, why)), Err(is)) => assert!(why.contains(is), "{schema}: {why}"),
                (was, _) => panic!("{schema}: {was:?}"),
            }
        }
    }

    /// Whom TermOS does not call has nothing to ask, and nobody hears of it.
    #[tokio::test(start_paused = true)]
    async fn none_is_asked_without_a_call() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let handler = Handler::new("x", Some(tx));
        let page = || Page::of("m", "https://example.com/").map(Ask::Page);
        for asked in [page(), Err("no".into())] {
            let answer = handler.ask(asked);
            let answer = tokio::time::timeout(std::time::Duration::from_secs(1), answer).await;
            assert_eq!(answer, Ok(Answer::Cancel));
        }
        assert!(rx.try_recv().is_err());
        let calling = handler.begins();
        let (answer, ()) = tokio::join!(handler.ask(page()), async {
            match rx.recv().await {
                Some(Heard::Asks(asked)) => asked.answer(Answer::Accept(None)),
                other => panic!("{other:?}"),
            }
        });
        assert_eq!(answer, Answer::Accept(None));
        drop(calling);
        assert_eq!(handler.ask(page()).await, Answer::Cancel);
        // Without a window it does not even say that it could be asked.
        assert!(
            Handler::new("x", None)
                .get_info()
                .capabilities
                .elicitation
                .is_none()
        );
    }
}
