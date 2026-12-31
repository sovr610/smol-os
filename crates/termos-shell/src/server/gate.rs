// SPDX-License-Identifier: GPL-3.0-or-later
//! Gates: an endpoint for each program that TermOS keeps in a sandbox (D-166).
//!
//! The session's socket opens panes and types into them, so whoever reaches it
//! is outside of any sandbox. It is therefore in none. A program in one gets a
//! gate instead, an endpoint of its own that says as whom it speaks:
//!
//! - **a plugin's** takes that plugin, with its token, and nobody else. The
//!   server opens it with the plugin;
//! - **an agent window's** takes what reads panes, and what the window's own
//!   agent reports ([`admit`]). `termos agent external` asks for it from
//!   outside (`gate.open`), and it is there as long as that connection.
//!
//! What a gate does not know it refuses, so a new method is closed until
//! somebody writes it down here.

use std::sync::atomic::{AtomicU64, Ordering};

use termos_core::config::agents::TermosMcpConfig;
use termos_core::container::Sid;
use termos_core::redact::Redactor;
use termos_core::runs::LineMask;
use tokio::task::{JoinHandle, JoinSet};

use super::*;

/// The most connections of one guest at once; more wait.
const CONNECTIONS: usize = 32;

/// So many more lines are looked at when a pane is read: a private key is
/// known by its header, which can be above what is shown.
const ABOVE: usize = 200;
/// The most lines `pane.read` gives.
const LINES: usize = 10_000;

/// Who speaks at a gate.
#[derive(Debug, Clone)]
pub(crate) enum Guest {
    Plugin(String),
    Window(Window),
}

/// An agent's window in the sandbox. What it says of itself counts for
/// nothing: this is from outside.
#[derive(Debug, Clone)]
pub(crate) struct Window {
    pub(crate) pane: PaneId,
    pub(crate) cli: String,
    pub(crate) account: Option<String>,
    /// Where it was started, and may write.
    pub(crate) folder: PathBuf,
}

/// An open gate. Dropped, it ends its connections and its endpoint.
#[derive(Debug)]
pub(crate) struct Gate {
    pub(crate) endpoint: PathBuf,
    pub(crate) n: u64,
    task: Task,
    closed: Option<Closed>,
}

/// Tells the server that a window's gate has closed.
#[derive(Debug)]
pub(super) struct Closed {
    pub(super) events: mpsc::UnboundedSender<Event>,
    pub(super) pane: PaneId,
    /// The record of the files it could change ([`Launcher::boxes_ended`]).
    ///
    /// [`Launcher::boxes_ended`]: termos_core::app::Launcher::boxes_ended
    pub(super) record: Option<String>,
}

impl Gate {
    pub(super) fn tells(mut self, closed: Closed) -> Self {
        self.closed = Some(closed);
        self
    }
}

impl Drop for Gate {
    fn drop(&mut self) {
        self.task.0.abort();
        local::remove_endpoint(&self.endpoint);
        if let Some(c) = self.closed.take() {
            let _ = c.events.send(Event::GateClosed {
                pane: c.pane,
                gate: self.n,
                record: c.record,
            });
        }
    }
}

/// A task that ends with who began it: a connection that is cut off leaves
/// none of its own behind. On Windows it stays open for as long as one half of
/// it does.
#[derive(Debug)]
pub(super) struct Task(pub(super) JoinHandle<()>);

impl Drop for Task {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Opens gates.
#[derive(Debug, Clone)]
pub(crate) struct Gates {
    paths: Paths,
    connector: Connector,
    allowed: PeerId,
}

impl Gates {
    pub(super) fn new(paths: Paths, connector: Connector, allowed: PeerId) -> Self {
        Self {
            paths,
            connector,
            allowed,
        }
    }

    /// Opens a gate for `guest`, who may be in `container` (Windows). Must be
    /// called in the server's runtime.
    pub(crate) fn open(&self, guest: Guest, container: Option<&Sid>) -> io::Result<Gate> {
        // Of all servers in this process: tests have several.
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let endpoint = self.paths.gate_path(std::process::id(), n);
        // With `-S` nobody has made it yet.
        #[cfg(unix)]
        termos_core::paths::ensure_private_dir(&self.paths.runtime_dir)?;
        let listener = LocalListener::bind_for(&endpoint, container).map_err(|e| {
            // It can be longer than a socket's path may be.
            io::Error::new(e.kind(), format!("{}: {e}", endpoint.display()))
        })?;
        let connector = Connector {
            guest: Some(Arc::new(guest)),
            ..self.connector.clone()
        };
        let task = tokio::spawn(serve(listener, connector, self.allowed.clone()));
        Ok(Gate {
            endpoint,
            n,
            task: Task(task),
            closed: None,
        })
    }

    /// Removes what servers that were killed left: sockets that nobody
    /// answers. Not one from just now: it may not listen yet.
    pub(crate) fn sweep(&self) {
        const NEW: Duration = Duration::from_secs(60);
        if cfg!(windows) {
            // Pipes go with their server.
            return;
        }
        let all = std::fs::read_dir(self.paths.gates_dir());
        for e in all.into_iter().flatten().flatten() {
            let made = e.metadata().and_then(|m| m.modified()).ok();
            let old = made.and_then(|t| t.elapsed().ok()).is_some_and(|t| t > NEW);
            let is_socket = e.path().extension().is_some_and(|x| x == "sock");
            if old && is_socket && !local::probe(&e.path()) {
                local::remove_endpoint(&e.path());
            }
        }
    }
}

async fn serve(mut listener: LocalListener, connector: Connector, allowed: PeerId) {
    let mut open = JoinSet::new();
    loop {
        tokio::select! {
            came = listener.accept(), if open.len() < CONNECTIONS => match came {
                Ok(stream) => {
                    open.spawn(handle_conn(stream, connector.clone(), allowed.clone()));
                }
                Err(e) => {
                    tracing::warn!("accept failed at a gate: {e}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            },
            Some(_) = open.join_next() => {}
        }
    }
}

/// What a sandboxed window is told of everything else.
fn refused() -> RpcError {
    RpcError::forbidden(
        "not from a sandboxed window: TermOS answers here only what reads panes and what this \
         window's own agent reports. Do it in a window outside the sandbox.",
    )
}

/// Whether `guest` may begin so.
pub(super) fn welcomes(guest: &Guest, hello: &Hello) -> Result<(), RpcError> {
    match (guest, hello.kind) {
        (Guest::Plugin(_), ConnKind::Plugin) | (Guest::Window(_), ConnKind::Control) => Ok(()),
        (Guest::Plugin(name), _) => Err(RpcError::forbidden(format!(
            "this endpoint is for the plugin `{name}` alone: say `hello` as `plugin`, with its token"
        ))),
        (Guest::Window(_), _) => Err(refused()),
    }
}

/// What becomes of a guest's request.
#[derive(Debug)]
pub(super) enum Admitted {
    /// To be answered like anybody's; the answer goes through [`shown`].
    Ask(Request, Shown),
    Say(Value),
}

/// What of an answer a guest gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Shown {
    AsIs,
    /// Which TermOS this is, not where its socket is.
    Info,
    Panes,
    /// So many lines of a pane, with its keys masked.
    Lines(usize),
}

/// Whether `guest` may ask `req`, and as what it counts. `rules`: what the
/// user denies agents. Their CLIs' MCP server goes by these too, but it runs
/// inside, where nobody has to use it.
pub(super) fn admit(
    guest: &Guest,
    rules: &TermosMcpConfig,
    mut req: Request,
) -> Result<Admitted, RpcError> {
    // A plugin's connection has methods of its own.
    let Guest::Window(window) = guest else {
        return Err(refused());
    };
    let allows = |tool: &str| match rules.denied_by(tool) {
        Some(rule) => Err(RpcError::forbidden(format!(
            "the user denies agents this ([agents.termos-mcp] deny = [\"{rule}\"])"
        ))),
        None => Ok(()),
    };
    let how = match req.method.as_str() {
        "server.info" => Shown::Info,
        "agent.running" | "agent.not-kept" | "agent.event" | "agent.ask" => Shown::AsIs,
        "pane.list" => {
            allows("list_panes")?;
            Shown::Panes
        }
        // Whatever the settings say, the user is asked for each of these: who
        // helps works outside of this sandbox.
        "helper.ask" => {
            allows("delegate_task")?;
            Shown::AsIs
        }
        "helper.wait" => {
            allows("wait_for_task")?;
            Shown::AsIs
        }
        "pane.wait" => {
            allows("wait_for_pane")?;
            Shown::AsIs
        }
        "pane.read" => {
            allows("read_pane")?;
            Shown::Lines(more_lines(&mut req))
        }
        _ => return Err(refused()),
    };
    if matches!(req.method.as_str(), "agent.event" | "agent.ask") && is_nowhere(&req) {
        // A session in the background. It ends with the window, so nobody
        // could answer it later, and what others ask is not its to end.
        if req.method == "agent.ask" {
            return Ok(Admitted::Say(json!({ "state": "not-held" })));
        }
        req.method = "agent.running".into();
    }
    if matches!(
        req.method.as_str(),
        "agent.event" | "agent.ask" | "agent.not-kept" | "helper.ask" | "helper.wait"
    ) {
        let params = req.params.get_or_insert_with(|| json!({}));
        let Value::Object(params) = params else {
            return Err(RpcError::invalid_params("parameters are an object"));
        };
        window.sign(params);
        if req.method.starts_with("helper.") {
            params.insert("boxed".into(), Value::from(true));
            let own = window.folder.display().to_string();
            params.insert("within".into(), Value::from(own));
        }
    }
    Ok(Admitted::Ask(req, how))
}

fn is_nowhere(req: &Request) -> bool {
    let pane = req.params.as_ref().and_then(|p| p.get("pane"));
    pane.is_none_or(Value::is_null)
}

/// Asks for more lines than `req` does, to know a key by its header; how many
/// it wanted.
fn more_lines(req: &mut Request) -> usize {
    let params = req.params.as_mut().and_then(Value::as_object_mut);
    let asked = |p: &serde_json::Map<String, Value>| p.get("lines").and_then(Value::as_u64);
    let wanted = params.as_deref().and_then(asked).unwrap_or(200);
    let wanted = usize::try_from(wanted).unwrap_or(LINES);
    let wanted = wanted.clamp(1, LINES - ABOVE);
    if let Some(p) = params {
        // What is no number stays, and is refused as anybody's.
        if p.get("lines").is_none_or(|l| l.is_u64() || l.is_null()) {
            p.insert("lines".into(), Value::from(wanted + ABOVE));
        }
    }
    wanted
}

impl Window {
    /// A report is of this window, whatever it says.
    fn sign(&self, params: &mut serde_json::Map<String, Value>) {
        params.insert("pane".into(), Value::from(self.pane.0));
        params.insert("cli".into(), Value::from(self.cli.as_str()));
        // The pane says which session. A process is another one outside.
        for not_its in ["session", "pid", "account"] {
            params.remove(not_its);
        }
        if let Some(a) = &self.account {
            params.insert("account".into(), Value::from(a.as_str()));
        }
        let cwd = params.get("cwd").and_then(Value::as_str).map(PathBuf::from);
        if cwd.is_some_and(|d| !self.has(&d)) {
            let own = self.folder.display().to_string();
            params.insert("cwd".into(), Value::from(own));
        }
    }

    /// Whether `dir` is in its folder, as it is written.
    fn has(&self, dir: &std::path::Path) -> bool {
        let up = std::path::Component::ParentDir;
        dir.starts_with(&self.folder) && !dir.components().any(|c| c == up)
    }
}

/// `v` as a guest gets it.
pub(super) fn shown(how: Shown, mut v: Value) -> Value {
    let mask = Redactor::new();
    let masked = |v: &mut Value| {
        if let Value::String(s) = v {
            *s = mask.text(s);
        }
    };
    match how {
        Shown::AsIs => {}
        Shown::Info => {
            if let Value::Object(all) = &mut v {
                all.retain(|k, _| ["pid", "version", "protocol", "rpc"].contains(&k.as_str()));
            }
        }
        Shown::Panes => {
            for pane in v.as_array_mut().into_iter().flatten() {
                for key in ["name", "title"] {
                    pane.get_mut(key).into_iter().for_each(masked);
                }
            }
        }
        Shown::Lines(most) => {
            if let Some(lines) = v.get_mut("lines") {
                *lines = mask_lines(&mask, lines, most);
            }
            if let Some(last) = v.get_mut("last_command") {
                last.get_mut("command").into_iter().for_each(masked);
                if let Some(output) = last.get_mut("output") {
                    *output = mask_lines(&mask, output, most);
                }
            }
        }
    }
    v
}

/// The last `most` of `lines`, with the keys in them masked. All are looked
/// at first.
fn mask_lines(mask: &Redactor, lines: &Value, most: usize) -> Value {
    let mut by_line = LineMask::new(mask.clone());
    let mut out = Vec::new();
    let all = lines.as_array().into_iter().flatten();
    for l in all.filter_map(Value::as_str) {
        by_line.line(l, &mut |l, _| out.push(l));
    }
    by_line.finish(&mut |l, _| out.push(l));
    // Some secrets go over the end of a line.
    let text = mask.text(&out.join("\n"));
    let lines: Vec<&str> = if out.is_empty() {
        Vec::new()
    } else {
        text.split('\n').collect()
    };
    let skip = lines.len().saturating_sub(most);
    Value::from(&lines[skip..])
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn window() -> Window {
        Window {
            pane: PaneId(7),
            cli: "claude".into(),
            account: Some("work".into()),
            folder: std::env::temp_dir().join("proj"),
        }
    }

    fn guest() -> Guest {
        Guest::Window(window())
    }

    fn ask(method: &str, params: Value) -> Result<Admitted, RpcError> {
        let rules = TermosMcpConfig::default();
        admit(&guest(), &rules, Request::new(1, method, Some(params)))
    }

    fn asked(method: &str, params: Value) -> (Request, Shown) {
        match ask(method, params) {
            Ok(Admitted::Ask(req, how)) => (req, how),
            other => panic!("{method}: {other:?}"),
        }
    }

    /// All that a window may ask. Whoever adds a method here has to say why a
    /// sandboxed program can have it.
    const MAY: [&str; 10] = [
        "server.info",
        "pane.list",
        "pane.read",
        "pane.wait",
        "agent.event",
        "agent.ask",
        "agent.running",
        "agent.not-kept",
        // Nothing starts without the user's yes, whatever the settings say; and
        // only its own come back.
        "helper.ask",
        "helper.wait",
    ];

    proptest! {
        #[test]
        fn a_gate_admits_only_what_is_listed(
            method in "(pane|agent|server|session|gate|clipboard|command|helper)[.](read|open|event|kill|get|run|ask|wait|[a-z-]{1,12})",
            pane in proptest::option::of(0u64..20),
        ) {
            let got = ask(&method, json!({ "pane": pane, "lines": 5 }));
            prop_assert_eq!(got.is_ok(), MAY.contains(&method.as_str()));
            let plugin = Guest::Plugin("clock".into());
            let rules = TermosMcpConfig::default();
            let req = Request::new(1, &method, None);
            prop_assert!(admit(&plugin, &rules, req).is_err());
        }

        #[test]
        fn a_helper_is_asked_for_from_inside_the_sandbox(
            method in "helper[.](ask|wait)",
            pane in any::<u64>(),
            boxed in proptest::option::of(any::<bool>()),
        ) {
            let outside = json!({
                "pane": pane, "boxed": boxed, "within": "/", "cwd": "/", "session": "other", "cli": "codex",
            });
            let (req, how) = asked(&method, outside);
            let params = req.params.expect("parameters");
            prop_assert_eq!(&params["pane"], 7);
            prop_assert_eq!(&params["boxed"], true);
            prop_assert_eq!(&params["within"], &json!(window().folder));
            prop_assert_eq!(&params["cwd"], &json!(window().folder));
            prop_assert_eq!(&params["cli"], "claude");
            prop_assert_eq!(how, Shown::AsIs);
            let rules = TermosMcpConfig {
                deny: vec!["delegate_task".into(), "wait_for_task".into()],
                ..TermosMcpConfig::default()
            };
            let req = Request::new(1, &method, Some(json!({})));
            prop_assert!(admit(&guest(), &rules, req).is_err());
        }

        #[test]
        fn a_report_is_always_of_its_own_pane(
            method in "agent[.](event|ask|not-kept)",
            pane in any::<u64>(),
            word in "[a-z$]{0,8}",
            up in any::<bool>(),
        ) {
            let own = window().folder;
            let cwd = if up { own.join("..").join(&word) } else { PathBuf::from("/").join(&word) };
            let (req, _) = asked(&method, json!({
                "pane": pane, "cli": word, "session": word, "account": word, "pid": 1,
                "cwd": cwd.display().to_string(), "message": word,
            }));
            let params = req.params.expect("parameters");
            prop_assert_eq!(&params["pane"], 7);
            prop_assert_eq!(&params["cli"], "claude");
            prop_assert_eq!(&params["account"], "work");
            prop_assert_eq!(&params["cwd"], &own.display().to_string());
            prop_assert_eq!(&params["message"], &word);
            prop_assert!(params.get("session").is_none() && params.get("pid").is_none());
        }
    }

    #[test]
    fn each_listed_method_is_admitted() {
        for method in MAY {
            assert!(ask(method, json!({ "pane": 1 })).is_ok(), "{method}");
        }
        // Below its own folder it may be anywhere.
        let deep = window().folder.join("web").display().to_string();
        let (req, _) = asked("agent.event", json!({ "pane": 7, "cwd": deep }));
        assert_eq!(req.params.expect("parameters")["cwd"], deep);
    }

    /// A session in the background: it neither asks here nor ends what others
    /// ask.
    #[test]
    fn a_report_without_a_pane_changes_nothing() {
        for params in [json!({}), json!({ "pane": null, "kind": "done" })] {
            let (req, _) = asked("agent.event", params.clone());
            assert_eq!(req.method, "agent.running");
            let said = ask("agent.ask", params);
            assert!(matches!(said, Ok(Admitted::Say(v)) if v["state"] == "not-held"));
        }
    }

    #[test]
    fn who_may_begin_at_a_gate() {
        let plugin = Guest::Plugin("clock".into());
        for kind in [ConnKind::Frontend, ConnKind::Control, ConnKind::Plugin] {
            let hello = Hello::new(kind);
            assert_eq!(
                welcomes(&guest(), &hello).is_ok(),
                kind == ConnKind::Control
            );
            assert_eq!(welcomes(&plugin, &hello).is_ok(), kind == ConnKind::Plugin);
        }
        let e = welcomes(&plugin, &Hello::new(ConnKind::Control)).expect_err("refused");
        assert!(e.message.contains("the plugin `clock` alone"), "{e:?}");
    }

    #[test]
    fn what_a_pane_shows_is_masked_and_denied_as_the_config_says() {
        let (req, how) = asked("pane.read", json!({ "pane": 1, "lines": 2 }));
        assert_eq!(req.params.expect("parameters")["lines"], 2 + ABOVE);
        // The header is above what is shown.
        let body = "b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAABFwAAAAdz";
        let answer = json!({
            "pane": 1,
            "lines": ["-----BEGIN OPENSSH PRIVATE KEY-----", body, "token=q8w7e6r5t4y3u2i1o0p9", "$ "],
            "last_command": { "command": "login --token=q8w7e6r5t4y3u2i1o0p9", "output": [body, "a", "b"] },
        });
        let v = shown(how, answer);
        let text = v.to_string();
        assert!(
            !text.contains("q8w7e6r5") && !text.contains("b3Blbn"),
            "{v}"
        );
        assert_eq!(v["lines"].as_array().map(Vec::len), Some(2), "{v}");
        assert_eq!(v["last_command"]["output"], json!(["a", "b"]));
        let panes = json!([{ "id": 1, "title": "token=q8w7e6r5t4y3u2i1o0p9", "cwd": "/w" }]);
        let v = shown(Shown::Panes, panes);
        assert!(
            !v.to_string().contains("q8w7") && v[0]["cwd"] == "/w",
            "{v}"
        );
        let info = json!({ "pid": 1, "version": "1", "socket": "/s", "name": "x" });
        assert_eq!(
            shown(Shown::Info, info),
            json!({ "pid": 1, "version": "1" })
        );

        let rules = TermosMcpConfig {
            deny: vec!["read_pane".into()],
            ..TermosMcpConfig::default()
        };
        for (method, may) in [
            ("pane.read", false),
            ("pane.wait", false),
            ("pane.list", true),
        ] {
            let req = Request::new(1, method, Some(json!({ "pane": 1 })));
            let got = admit(&guest(), &rules, req);
            assert_eq!(got.is_ok(), may, "{method}");
            if let Err(e) = got {
                assert!(e.message.contains("read_pane"), "{e:?}");
            }
        }
    }
}
