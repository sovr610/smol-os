// SPDX-License-Identifier: GPL-3.0-or-later
//! `termos mcp login|logout|list` (D-161): the real program on a terminal,
//! with a stand-in for the MCP server and its service.

mod common;
#[path = "../../termos-ai/tests/common/mod.rs"]
mod servers;

use std::sync::Arc;
use std::time::Duration;

use common::{Env, Termos};
use servers::service::{Service, Ways, get, sign_in_at};

const PASS: &str = "a long passphrase";
const LONG: Duration = Duration::from_secs(60);

fn env(service: &Service) -> Arc<Env> {
    Env::new(&format!(
        "[secrets]\nstore = \"file\"\n[agents.mcp.tracker]\nurl = \"{}\"\n\
         [agents.mcp.files]\ncommand = [\"srv\"]\n\
         [agents.profiles.default]\nmcp-servers = [\"tracker\"]\n",
        service.url()
    ))
}

/// A secrets file as the user has made it before.
fn secrets_file(env: &Env) -> termos_ai::secrets::SecretStore {
    use termos_ai::secrets::{Backend, SecretStore, file_path};
    let file = file_path(&env.paths().data_dir);
    let store = SecretStore::with_backend(Backend::File, file).with_work_factor(2);
    let pass = secrecy::SecretString::from(PASS.to_owned());
    store.create(pass).expect("a secrets file");
    store
}

fn output(env: &Env, args: &[&str]) -> (bool, String) {
    let out = env.run(args);
    let text = [out.stdout, out.stderr].concat();
    (
        out.status.success(),
        String::from_utf8_lossy(&text).into_owned(),
    )
}

/// The page's address, over the rows it takes.
fn page(screen: &str) -> String {
    let rows = screen.lines().map(str::trim_end);
    let rows = rows.skip_while(|r| !r.starts_with("http"));
    rows.take_while(|r| !r.is_empty()).collect()
}

/// What is between the borders of the window in which a row begins with
/// `text`.
#[cfg(unix)]
fn inside(screen: &str, text: &str) -> String {
    let rows: Vec<Vec<char>> = screen.lines().map(|l| l.chars().collect()).collect();
    let begins = format!("│{text}");
    let first = screen.lines().find_map(|l| l.split_once(&begins));
    let from = first.expect("a row in a window").0.chars().count() + 1;
    let row = |r: &Vec<char>| {
        let inner = r.iter().skip(from).take_while(|c| **c != '│');
        inner.collect::<String>()
    };
    rows.iter().map(row).collect::<Vec<_>>().join("\n")
}

fn on_the_web<T>(f: impl Future<Output = T>) -> T {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(f)
}

/// Waits for the page, whose address ends before what is said after it.
fn waits(t: &Termos) -> String {
    let screen = t.wait_for("the page", LONG, |s| s.contains("Ctrl+C stops."));
    page(&screen)
}

fn login(env: &Arc<Env>) -> Termos {
    Termos::spawn(
        Arc::clone(env),
        &["mcp", "login", "tracker", "--no-browser", "--wait"],
    )
}

#[test]
fn signs_in_lists_and_signs_out() {
    let s = Service::start(Ways::default());
    let env = env(&s);
    let (ok, said) = output(&env, &["mcp", "list"]);
    assert!(ok, "{said}");
    assert!(said.contains("termos mcp login NAME"), "{said}");
    assert!(said.contains("runs on this computer"), "{said}");

    // Nobody is there to sign in, and nothing is asked of the server.
    let (ok, said) = output(&env, &["mcp", "login", "tracker"]);
    assert!(!ok && said.contains("run this in a terminal"), "{said}");
    assert_eq!(s.server.requests().len(), 0);

    // The secrets file comes first: a code does not wait for a passphrase.
    let mut t = login(&env);
    let asks = t.wait_for("a passphrase", LONG, |s| s.contains("New passphrase:"));
    assert_eq!(s.server.requests().len(), 0);
    // Whoever came to sign in at a service would type that password.
    for part in [
        "To keep your sign-in to tracker",
        "not tracker's password",
        "8 characters or more",
    ] {
        let flat = asks.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(flat.contains(part), "{part} in {asks}");
    }
    t.send(b"short\r");
    t.wait_for("another try", LONG, |s| {
        s.contains("Use at least 8 characters.") && s.matches("New passphrase:").count() == 2
    });
    t.send(format!("{PASS}\r").as_bytes());
    t.wait_for("the same", LONG, |s| s.contains("The same again:"));
    t.send(format!("{PASS}\r").as_bytes());
    let address = waits(&t);
    assert!(t.screen().contains("The page is at 127.0.0.1:"));
    let status = on_the_web(async { get(&sign_in_at(&address).await).await.0 });
    assert_eq!(status, 200);
    let done = t.wait_for("the end", LONG, |s| s.contains("[press Enter to close]"));
    assert!(done.contains("Signed in to tracker."), "{done}");
    assert!(done.contains("TermOS renews it by itself."), "{done}");
    assert!(done.contains("Go back to the agent's window"), "{done}");
    t.send(b"\r");
    assert!(t.wait_exit(LONG).success());
    let (_, said) = output(&env, &["mcp", "list"]);
    assert!(said.contains("signed in at 127.0.0.1:"), "{said}");
    assert!(said.contains("renews itself"), "{said}");

    // Nobody should think that this secret is of no use.
    let mut t = Termos::spawn(Arc::clone(&env), &["secret", "list"]);
    t.wait_for("the passphrase", LONG, |s| s.contains("Passphrase"));
    t.send(format!("{PASS}\r").as_bytes());
    t.wait_output(LONG, "(the sign-in to MCP server tracker)");
    assert!(t.wait_exit(LONG).success());

    // Again, over SSH: the browser cannot come back, and the address it ended
    // at is pasted. It is not shown.
    let mut t = login(&env);
    t.wait_for("the passphrase", LONG, |s| s.contains("Passphrase for"));
    t.send(format!("{PASS}\r").as_bytes());
    let address = waits(&t);
    let back = on_the_web(sign_in_at(&address));
    t.send(b"what is this\r");
    t.wait_for("a word on it", LONG, |s| {
        s.contains("Paste the whole address")
    });
    t.send(back.as_bytes());
    // The rest of the end of a pasted line: no letter of it.
    t.send(b"\n");
    t.send(b"\r");
    let done = t.wait_for("the end", LONG, |s| s.contains("[press Enter to close]"));
    assert!(done.contains("Signed in to tracker."), "{done}");
    t.send(b"\r");
    assert!(t.wait_exit(LONG).success());
    let all = t.raw_output();
    assert!(!all.contains("canary"), "{all}");
    // It was known at the service from the first time.
    assert_eq!(s.known().registered.len(), 1);

    let mut t = Termos::spawn(Arc::clone(&env), &["mcp", "logout", "tracker"]);
    t.wait_for("the passphrase", LONG, |s| s.contains("Passphrase"));
    t.send(format!("{PASS}\r").as_bytes());
    t.wait_output(LONG, "The service has ended them, too.");
    assert!(t.wait_exit(LONG).success());
    assert_eq!(s.known().revoked, ["refresh_token", "access_token"]);
    let (_, said) = output(&env, &["mcp", "list"]);
    assert!(said.contains("not signed in"), "{said}");
    let (ok, said) = output(&env, &["mcp", "logout", "tracker"]);
    assert!(ok && said.contains("You are not signed in"), "{said}");
}

/// What excludes each other shows before a window is opened.
#[test]
fn the_check_of_the_config_knows_the_servers() {
    let env = Env::new(
        "[agents.mcp.a]\nurl = \"https://mcp.example.com/mcp\"\nkey = \"keyring:a\"\n\
         scopes = [\"read\"]\n[agents.mcp.b]\nurl = \"https://mcp.example.com/mcp\"\n",
    );
    let (ok, said) = output(&env, &["config", "check"]);
    assert!(
        !ok && said.contains("MCP server a: it has a `key`"),
        "{said}"
    );
    assert!(!said.contains("MCP server b"), "{said}");
}

#[test]
fn what_stands_against_a_sign_in_is_said_and_it_can_be_stopped() {
    let s = Service::start(Ways::default());
    let env = env(&s);
    for (name, why) in [
        ("other", "there are files, tracker"),
        ("files", "runs on this computer"),
    ] {
        let mut t = Termos::spawn(Arc::clone(&env), &["mcp", "login", name]);
        t.wait_output(LONG, "termos: ");
        assert!(!t.wait_exit(LONG).success());
        let said = t.screen().replace('\n', " ");
        let said = said.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(said.contains(why), "{said}");
    }
    let mut t = Termos::spawn(
        Arc::clone(&env),
        &["mcp", "login", "tracker", "--no-browser"],
    );
    t.wait_for("a passphrase", LONG, |s| s.contains("New passphrase:"));
    t.send(format!("{PASS}\r").as_bytes());
    t.wait_for("the same", LONG, |s| s.contains("The same again:"));
    t.send(format!("{PASS}\r").as_bytes());
    waits(&t);
    t.send(b"\x03");
    t.wait_output(LONG, "Stopped: nothing has changed.");
    assert!(!t.wait_exit(LONG).success());
    let (_, said) = output(&env, &["mcp", "list"]);
    assert!(said.contains("not signed in"), "{said}");
}

/// The page comes up in the user's browser, once.
#[cfg(target_os = "linux")]
#[test]
fn the_browser_opens_the_page() {
    let s = Service::start(Ways::default());
    let bin = tempfile::tempdir().expect("tempdir");
    let opened = bin.path().join("opened");
    common::write_script(
        &bin.path().join("xdg-open"),
        &format!("#!/bin/sh\necho \"$*\" >> '{}'\n", opened.display()),
    );
    let path = std::env::var("PATH").unwrap_or_default();
    let path = format!("{}:{path}", bin.path().display());
    let env = Env::with_vars(
        &format!(
            "[secrets]\nstore = \"file\"\n[agents.mcp.tracker]\nurl = \"{}\"\n",
            s.url()
        ),
        vec![("PATH", path.into()), ("DISPLAY", ":77".into())],
    );
    let mut t = Termos::spawn(Arc::clone(&env), &["mcp", "login", "tracker"]);
    t.wait_for("a passphrase", LONG, |s| s.contains("New passphrase:"));
    t.send(format!("{PASS}\r").as_bytes());
    t.wait_for("the same", LONG, |s| s.contains("The same again:"));
    t.send(format!("{PASS}\r").as_bytes());
    let address = waits(&t);
    let start = std::time::Instant::now();
    let read = || std::fs::read_to_string(&opened).unwrap_or_default();
    while !read().ends_with('\n') {
        assert!(start.elapsed() < LONG, "nothing was opened");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(read(), format!("{address}\n"));
    t.send(b"\x03");
    t.wait_exit(LONG);
}

/// The whole way in the real desktop: the agent's window says that the server
/// wants a sign-in, its key opens the window for it, and when that closes the
/// agent has the server's tools.
#[test]
fn from_the_agents_window_and_back() {
    use servers::long::{Chat, Step};
    let s = Service::start(Ways::default());
    let (model, _) = Chat::new(200_000, |results| {
        if results == 0 {
            Step::Call(vec![("mcp__tracker__find", serde_json::json!({}))])
        } else {
            Step::Say("All done here.")
        }
    })
    .start();
    let config = format!(
        "[agents.providers.lab]\nkind = \"openai-compatible\"\nbase-url = \"{}/v1\"\n\
         [agents.profiles.default]\nmodel = \"fixture-coder\"\nmcp-servers = [\"tracker\"]\n\
         tools = {{ mcp = \"allow\" }}\n\
         [agents.mcp.tracker]\nurl = \"{}\"\n[secrets]\nstore = \"file\"\n",
        model.base,
        s.url()
    );
    // Over SSH no browser of this computer comes up.
    let env = Env::with_vars(&config, vec![("SSH_TTY", "/dev/pts/9".into())]);
    secrets_file(&env);
    let t = Termos::spawn(Arc::clone(&env), &[]);
    t.wait_ready();
    t.send(b"\x02a");
    // Nobody is asked for a passphrase before there is something to read.
    t.wait_for("the window", LONG, |s| {
        s.contains("tracker wants you to sign in: Ctrl+L.")
    });
    t.send(b"\x0c");
    t.wait_for("the passphrase", LONG, |s| s.contains("Passphrase for"));
    t.send(format!("{PASS}\r").as_bytes());
    let screen = t.wait_for("the page", LONG, |s| s.contains("Ctrl+C stops."));
    // Whose page it is can be read in a small window, too. The address begins
    // above it by then, and each of its rows is a link to all of it.
    assert!(screen.contains("The page is at 127.0.0.1:"), "{screen}");
    let drawn = t.raw_output();
    let link = drawn.split("\x1b]8;;").find(|l| l.starts_with("http"));
    let address = link.and_then(|l| l.split('\x1b').next());
    let address = address.expect("a link").to_owned();
    // An agent can neither end it with an account of somebody else, nor read
    // what it would need for that.
    let pane = |method: &str, params: &str| {
        let out = t.run(&["msg", method, params]);
        let text = [out.stdout, out.stderr].concat();
        let text = String::from_utf8_lossy(&text).into_owned();
        (out.status.success(), text)
    };
    let (typed, why) = pane(
        "pane.send-text",
        r#"{"text":"http://localhost/callback\r"}"#,
    );
    assert!(!typed && why.contains("only the user answers"), "{why}");
    let query = address.split_once("state=").expect("a state").1;
    let state = query.split('&').next().expect("its value");
    let shown = (1..9).map(|id| pane("pane.read", &format!(r#"{{"pane":{id}}}"#)).1);
    let shown = shown.collect::<String>();
    assert!(shown.contains(state), "{shown}");
    // What agents get of it.
    let masked = termos_ai::redact::Redactor::new().text(&shown);
    assert!(!masked.contains(state), "{masked}");
    let status = on_the_web(async { get(&sign_in_at(&address).await).await.0 });
    assert_eq!(status, 200);
    t.wait_for("the end", LONG, |s| s.contains("[press Enter to close]"));
    t.send(b"\r");
    // The desktop's own process has not opened the secrets file yet.
    t.wait_for("the passphrase", LONG, |s| s.contains("Enter unlocks"));
    t.send(format!("{PASS}\r").as_bytes());
    t.wait_for("the server", LONG, |s| {
        s.contains("tracker is connected: 1 tool.")
    });
    t.send(b"find it\r");
    t.wait_for("the answer", LONG, |s| s.contains("All done here."));
    assert_eq!(s.calls("tools/call").len(), 1);
    assert!(!t.raw_output().contains("canary"));
}

/// A local server's token comes from the secret store, also through the
/// sandbox, which keeps the user's own from it. What the server prints of it
/// is masked.
#[cfg(unix)]
#[test]
fn a_local_server_gets_its_secrets_and_no_others() {
    let env = Env::with_vars(
        "[agents.providers.lab]\nkind = \"openai-compatible\"\nbase-url = \"http://127.0.0.1:9/v1\"\n\
         [agents.profiles.default]\nmodel = \"fixture-coder\"\nmcp-servers = [\"files\", \"other\"]\n\
         [agents.mcp.files]\ncommand = [\"/bin/sh\", \"-c\", \"echo got $API_TOKEN of ${#API_TOKEN}, ${MY_TOKEN:-nothing} >&2; exit 3\"]\n\
         env = { API_TOKEN = \"keyring:files\" }\n\
         [agents.mcp.other]\ncommand = [\"/bin/true\"]\nenv = { API_TOKEN = \"keyring:missing\" }\n\
         [secrets]\nstore = \"file\"\n",
        vec![("MY_TOKEN", "own-canary".into())],
    );
    let store = secrets_file(&env);
    let value = secrecy::SecretString::from("env-canary-12".to_owned());
    store.set("files", value).expect("set");
    let t = Termos::spawn_sized(Arc::clone(&env), &[], (80, 40));
    t.wait_ready();
    t.send(b"\x02a");
    t.wait_for("the passphrase", LONG, |s| s.contains("Enter unlocks"));
    t.send(format!("{PASS}\r").as_bytes());
    let screen = t.wait_for("the window", LONG, |s| s.contains("Enter sends"));
    let said = inside(&screen, " default · lab").replace('\n', " ");
    let said = said.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(said.contains("got [redacted] of 13, nothing"), "{said}");
    assert!(said.contains("no secret named `missing`"), "{said}");
    assert!(!t.raw_output().contains("canary"));
}
