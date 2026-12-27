// SPDX-License-Identifier: GPL-3.0-or-later
//! Signing in to an MCP server (D-161), against a stand-in for the server and
//! its service: what is trusted, who is waited for, what is kept, and how it
//! is renewed.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::behind_a_proxy;
use common::service::{Service, Ways, get, sign_in_at};
use secrecy::{ExposeSecret, SecretString};
use serde_json::json;
use termos_ai::mcp::oauth::{self, SignInError};
use termos_ai::mcp::tokens::{Entry, SignIns};
use termos_ai::mcp::{Hub, Launch, Why};
use termos_ai::secrets::{Backend, SecretStore};
use termos_core::config::agents::{McpServerConfig, SandboxMode, SecretRef};
use tokio::sync::mpsc;

fn config(s: &Service) -> McpServerConfig {
    McpServerConfig {
        url: Some(s.url()),
        ..McpServerConfig::default()
    }
}

fn text(s: &str) -> SecretString {
    SecretString::from(s.to_owned())
}

fn sign_ins(dir: &tempfile::TempDir) -> Arc<SignIns> {
    let file = dir.path().join("secrets.age");
    let there = file.exists();
    let store = SecretStore::with_backend(Backend::File, file).with_work_factor(2);
    if there {
        store.unlock(text("pass phrase")).expect("unlock");
    } else {
        store.create(text("pass phrase")).expect("create");
    }
    Arc::new(SignIns::new(&dir.path().join("state"), Arc::new(store)))
}

/// Signs in as a user with a browser on this computer does.
async fn signed_in(
    cfg: &McpServerConfig,
    secret: Option<SecretString>,
    earlier: Option<Entry>,
) -> Result<Entry, SignInError> {
    let waiting = oauth::begin("tracker", cfg, secret, earlier).await?;
    let page = waiting.page().url.clone();
    let (_keep, mut pasted) = mpsc::channel(1);
    let browser = async {
        let back = sign_in_at(&page).await;
        let (status, _, body) = get(&back).await;
        assert_eq!(status, 200);
        assert!(body.contains("close this page"), "{body}");
    };
    let (entry, ()) = tokio::join!(waiting.finish(&mut pasted, |_| {}), browser);
    entry
}

/// The same, where nothing goes wrong.
async fn hub(cfg: &McpServerConfig, sign_ins: &Arc<SignIns>) -> Hub {
    let hub = start(cfg, sign_ins).await;
    assert_eq!(hub.problems, Vec::<String>::new());
    hub
}

/// Starts a session's connection to the server.
async fn start(cfg: &McpServerConfig, sign_ins: &Arc<SignIns>) -> Hub {
    let names = ["tracker".to_owned()];
    let configs = [(names[0].clone(), cfg.clone())].into();
    let caps = termos_ai::sandbox::Capabilities::none();
    let here = std::env::temp_dir();
    let launch = Launch {
        caps: &caps,
        mode: SandboxMode::Off,
        helper: None,
        workspace: &here,
        hidden: &[],
        asks: None,
        sign_ins: Some(Arc::clone(sign_ins)),
    };
    Hub::start(&names, &configs, &[].into(), &launch).await
}

async fn call(hub: &Hub) -> (String, bool) {
    hub.call("tracker", "find", &json!({})).await
}

fn why(hub: &Hub) -> Option<Why> {
    hub.signed_out().remove("tracker").map(|s| s.why)
}

#[tokio::test]
async fn signs_in_registers_once_and_calls_a_tool() {
    let s = Service::start(Ways::default());
    let cfg = config(&s);
    let entry = signed_in(&cfg, None, None).await.expect("signed in");
    assert_eq!(entry.resource, s.server.base);
    assert!(entry.client.registered);

    let page = s.requests("/authorize").remove(0).path;
    let base = s.server.base.replace(':', "%3A").replace('/', "%2F");
    for part in [
        "code_challenge_method=S256".to_owned(),
        format!("resource={base}"),
        "scope=read&".into(),
        "redirect_uri=http%3A%2F%2Flocalhost%3A".into(),
    ] {
        assert!(page.contains(&part), "{part} in {page}");
    }
    {
        let known = s.known();
        assert_eq!(known.registered.len(), 1);
        assert_eq!(known.registered[0]["client_name"], "TermOS");
        assert_eq!(known.registered[0]["application_type"], "native");
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let all = sign_ins(&dir);
    all.keep("tracker", &entry).expect("kept");
    let mark = all.mark("tracker").expect("a mark");
    assert!(mark.renews && mark.until.is_none() && !mark.ended);
    let hub = hub(&cfg, &all).await;
    let (said, failed) = call(&hub).await;
    assert!(!failed, "{said}");
    assert!(why(&hub).is_none());
    hub.shutdown().await;

    // Once more: it is known there, and comes back to the same port.
    let again = signed_in(&cfg, None, Some(entry.clone())).await;
    let again = again.expect("signed in again");
    assert_eq!(s.known().registered.len(), 1);
    assert_eq!(again.client.id, entry.client.id);
    assert_eq!(again.client.redirect, entry.client.redirect);
    // The port is taken by now: another one has to be registered.
    let port = reqwest::Url::parse(&entry.client.redirect).expect("url");
    let port = port.port().expect("a port");
    let _other = std::net::TcpListener::bind(("127.0.0.1", port)).expect("free");
    let third = signed_in(&cfg, None, Some(entry.clone())).await;
    assert_ne!(
        third.expect("signed in").client.redirect,
        entry.client.redirect
    );
    assert_eq!(s.known().registered.len(), 2);
}

/// The window says to add the rights that are missing. The service gives the
/// client it knows no others, so there has to be a new one.
#[tokio::test]
async fn more_rights_need_a_new_registration() {
    let s = Service::start(Ways::default());
    let mut cfg = config(&s);
    let entry = signed_in(&cfg, None, None).await.expect("signed in");
    assert_eq!(entry.scopes, ["read"]);
    cfg.scopes = vec!["read".into(), "write".into()];
    let more = signed_in(&cfg, None, Some(entry)).await;
    let more = more.expect("signed in with more");
    assert_eq!(s.known().registered.len(), 2);
    // Fewer are no reason for one.
    cfg.scopes = vec!["write".into()];
    let fewer = signed_in(&cfg, None, Some(more)).await;
    assert_eq!(fewer.expect("signed in with fewer").scopes, ["write"]);
    assert_eq!(s.known().registered.len(), 2);
}

/// What an app of the user's own needs (Slack): its id, secret, port and
/// rights, and the server registers nobody.
#[tokio::test]
async fn an_app_of_the_users_own_signs_in() {
    let s = Service::start(Ways {
        registers: false,
        ..Ways::default()
    });
    let mut cfg = config(&s);
    let e = oauth::begin("tracker", &cfg, None, None).await;
    let e = e.expect_err("nobody registers");
    assert_eq!(e, SignInError::NoRegistration("tracker".into()));
    assert!(e.to_string().contains("client-id"), "{e}");

    let free = std::net::TcpListener::bind("127.0.0.1:0").expect("a port");
    let port = free.local_addr().expect("addr").port();
    drop(free);
    cfg.client_id = Some("my-app".into());
    cfg.client_secret = Some(SecretRef::parse("keyring:app").expect("ref"));
    cfg.callback_port = std::num::NonZeroU16::new(port);
    cfg.scopes = vec!["search:read".into(), "chat:write".into()];
    let secret = text("app-canary-secret");
    let entry = signed_in(&cfg, Some(secret), None).await;
    let entry = entry.expect("signed in");
    assert_eq!(entry.client.id, "my-app");
    let page = s.requests("/authorize").remove(0).path;
    assert!(page.contains("scope=search%3Aread+chat%3Awrite&"), "{page}");
    assert!(page.contains(&format!("localhost%3A{port}%2F")), "{page}");
    assert!(page.contains("client_id=my-app&"), "{page}");
    // Its secret goes to the token endpoint, and stays with the sign-in: a
    // session renews without the config's.
    let auth = s.requests("/token").remove(0);
    assert!(
        auth.header("authorization")
            .is_some_and(|a| a.starts_with("Basic ")),
        "{auth:?}"
    );
    assert!(entry.client.secret.is_some());
}

/// Each of these is refused before the user sees a page.
#[tokio::test]
async fn a_service_that_cannot_be_trusted_is_refused() {
    let no_pkce = |e: &SignInError| matches!(e, SignInError::NoPkce(_));
    let doubtful = |e: &SignInError| matches!(e, SignInError::NotTrusted(..));
    let elsewhere = |field, address: &str| Ways {
        elsewhere: Some((field, address.to_owned())),
        ..Ways::default()
    };
    type Fits = dyn Fn(&SignInError) -> bool;
    let cases: Vec<(&str, Ways, &Fits)> = vec![
        (
            "no word about PKCE",
            Ways {
                pkce: None,
                ..Ways::default()
            },
            &no_pkce,
        ),
        (
            "only the weak way",
            Ways {
                pkce: Some(vec!["plain"]),
                ..Ways::default()
            },
            &no_pkce,
        ),
        (
            "a script for a page",
            elsewhere("authorization_endpoint", "javascript:alert(1)"),
            &doubtful,
        ),
        (
            "a page in the clear",
            elsewhere("authorization_endpoint", "http://example.com/a"),
            &doubtful,
        ),
        (
            "tokens in the clear",
            elsewhere("token_endpoint", "http://example.com/t"),
            &doubtful,
        ),
        (
            "registering in the clear",
            elsewhere("registration_endpoint", "http://example.com/r"),
            &doubtful,
        ),
        (
            "it says it is another",
            elsewhere("issuer", "https://accounts.example.com"),
            &doubtful,
        ),
    ];
    for (what, ways, fits) in cases {
        let s = Service::start(ways);
        let e = oauth::begin("tracker", &config(&s), None, None).await;
        let e = e.expect_err(what);
        assert!(fits(&e), "{what}: {e:?}");
        for path in ["/register", "/token", "/authorize"] {
            assert_eq!(s.requests(path).len(), 0, "{what}: {path}");
        }
    }
    // One that publishes nothing: no address is guessed.
    let s = Service::start(Ways {
        silent: true,
        ..Ways::default()
    });
    let e = oauth::begin("tracker", &config(&s), None, None).await;
    let e = e.expect_err("nothing there");
    assert_eq!(e, SignInError::NoWay("tracker".into()));
    assert_eq!(s.requests("/register").len(), 0);
}

/// A page on another host can send a code of another service here: without
/// `iss` nobody would know.
#[tokio::test]
async fn a_page_elsewhere_has_to_say_who_answers() {
    let page = |promises_issuer| Ways {
        elsewhere: Some((
            "authorization_endpoint",
            "https://pages.example.net/authorize".into(),
        )),
        promises_issuer,
        ..Ways::default()
    };
    let s = Service::start(page(false));
    let e = oauth::begin("tracker", &config(&s), None, None).await;
    let e = e.expect_err("no word who answers").to_string();
    assert!(e.contains("pages.example.net"), "{e}");
    assert_eq!(s.requests("/register").len(), 0);
    let s = Service::start(page(true));
    let waiting = oauth::begin("tracker", &config(&s), None, None).await;
    assert_eq!(waiting.expect("a page").page().host, "pages.example.net");
}

#[tokio::test]
async fn an_answer_from_elsewhere_is_refused() {
    for (what, issuer) in [
        ("another", Some("https://evil.example")),
        ("none, although it is promised", None),
    ] {
        let s = Service::start(Ways {
            issuer,
            ..Ways::default()
        });
        let e = signed_in(&config(&s), None, None).await.expect_err(what);
        assert!(matches!(e, SignInError::NotTrusted(..)), "{what}: {e:?}");
        assert_eq!(s.requests("/token").len(), 0, "{what}");
    }
    // Who does not promise it need not send it.
    let s = Service::start(Ways {
        issuer: None,
        promises_issuer: false,
        ..Ways::default()
    });
    signed_in(&config(&s), None, None).await.expect("signed in");
}

#[tokio::test]
async fn a_strangers_callback_does_not_end_the_waiting() {
    let s = Service::start(Ways::default());
    let waiting = oauth::begin("tracker", &config(&s), None, None).await;
    let waiting = waiting.expect("a page");
    let page = waiting.page().url.clone();
    let (_keep, mut pasted) = mpsc::channel(1);
    let strangers = async {
        let back = sign_in_at(&page).await;
        let url = reqwest::Url::parse(&back).expect("an address");
        let port = url.port().expect("a port");
        // A browser keeps one ready, and says nothing on it.
        let silent = tokio::net::TcpStream::connect(("127.0.0.1", port)).await;
        let here = format!("http://127.0.0.1:{port}");
        for other in [
            format!("{here}/callback?code=x&state=wrong"),
            format!("{here}/callback?error=access_denied&state=wrong"),
            format!("{here}/callback?error=access_denied"),
            format!("{here}/favicon.ico"),
            format!("{here}/"),
        ] {
            let (status, _, body) = get(&other).await;
            assert_eq!((status, body.as_str()), (404, ""), "{other}");
        }
        assert_eq!(s.requests("/token").len(), 0);
        let (status, ..) = get(&back).await;
        assert_eq!(status, 200);
        drop(silent);
    };
    let (entry, ()) = tokio::join!(waiting.finish(&mut pasted, |_| {}), strangers);
    entry.expect("signed in");
}

/// Over SSH the browser ends at an address of the user's own computer, where
/// nobody waits.
#[tokio::test]
async fn the_whole_address_can_be_pasted() {
    let s = Service::start(Ways::default());
    let waiting = oauth::begin("tracker", &config(&s), None, None).await;
    let waiting = waiting.expect("a page");
    let back = sign_in_at(&waiting.page().url).await;
    let (tx, mut pasted) = mpsc::channel(4);
    let wrong = back.replace("state=", "state=x");
    for t in ["what is this", &wrong, &format!("  {back}\r\n")] {
        tx.send(text(t)).await.expect("send");
    }
    let mut said = Vec::new();
    let entry = waiting
        .finish(&mut pasted, |t| said.push(t.to_owned()))
        .await;
    entry.expect("signed in");
    assert_eq!(said.len(), 2, "{said:?}");
    assert!(said[0].contains("whole address"), "{said:?}");
    assert!(said[1].contains("another sign-in"), "{said:?}");
    // What was pasted is in none of it.
    assert!(!said.concat().contains("canary"), "{said:?}");
}

#[tokio::test]
async fn no_is_said_as_no() {
    let s = Service::start(Ways {
        denies: true,
        ..Ways::default()
    });
    let e = signed_in(&config(&s), None, None).await.expect_err("no");
    let SignInError::Refused(_, words) = &e else {
        panic!("{e:?}")
    };
    // Without what a terminal would act on.
    assert_eq!(words, "The user said no[31m (access_denied)");
    assert_eq!(s.requests("/token").len(), 0);
}

#[tokio::test]
async fn nobody_waits_for_ever() {
    let s = Service::start(Ways::default());
    let waiting = oauth::begin("tracker", &config(&s), None, None).await;
    let waiting = waiting.expect("a page");
    // From here on the time runs as fast as nothing happens.
    tokio::time::pause();
    let (_keep, mut pasted) = mpsc::channel(1);
    let e = waiting
        .finish(&mut pasted, |_| {})
        .await
        .expect_err("time up");
    assert!(e.to_string().contains("termos mcp logout tracker"), "{e}");
}

/// Slack says no with the status of a yes.
#[tokio::test]
async fn refusals_that_look_like_a_success_are_understood() {
    let s = Service::start(Ways {
        refuses_tokens: Some((200, json!({"ok": false, "error": "invalid_code"}))),
        ..Ways::default()
    });
    let e = signed_in(&config(&s), None, None).await.expect_err("no");
    let SignInError::Failed(_, words) = &e else {
        panic!("{e:?}")
    };
    assert!(words.contains("invalid_code"), "{words}");

    s.change(|w| w.refuses_tokens = None);
    let dir = tempfile::tempdir().expect("tempdir");
    let all = sign_ins(&dir);
    let entry = signed_in(&config(&s), None, None).await.expect("signed in");
    all.keep("tracker", &entry).expect("kept");
    let hub = hub(&config(&s), &all).await;
    let refusal = json!({"ok": false, "error": "invalid_refresh_token"});
    s.change(|w| w.refuses_tokens = Some((200, refusal)));
    s.ends_access();
    let (said, failed) = call(&hub).await;
    assert!(failed && said.contains("has to sign in"), "{said}");
    assert_eq!(why(&hub), Some(Why::Ended));
    hub.shutdown().await;
}

#[tokio::test]
async fn two_windows_renew_one_after_the_other() {
    let s = Service::start(Ways::default());
    let cfg = config(&s);
    let dir = tempfile::tempdir().expect("tempdir");
    let first = sign_ins(&dir);
    let entry = signed_in(&cfg, None, None).await.expect("signed in");
    first.keep("tracker", &entry).expect("kept");
    // Another TermOS, with a store of its own.
    let second = sign_ins(&dir);
    let (a, b) = (hub(&cfg, &first).await, hub(&cfg, &second).await);
    for round in 1..=3 {
        s.ends_access();
        let (x, y) = tokio::join!(call(&a), call(&b));
        for (said, failed) in [x, y] {
            assert!(!failed, "{said}");
        }
        let known = s.known();
        assert_eq!(known.reused, 0, "round {round}");
        // Who came second took what the first had got.
        assert_eq!(known.renewals, round);
    }
    a.shutdown().await;
    b.shutdown().await;
}

/// A token that ends soon is renewed before it is used.
#[tokio::test]
async fn a_token_is_renewed_before_it_ends() {
    let s = Service::start(Ways {
        lasts: Some(0),
        ..Ways::default()
    });
    let cfg = config(&s);
    let dir = tempfile::tempdir().expect("tempdir");
    let all = sign_ins(&dir);
    let entry = signed_in(&cfg, None, None).await.expect("signed in");
    all.keep("tracker", &entry).expect("kept");
    s.change(|w| w.lasts = Some(3600));
    let hub = hub(&cfg, &all).await;
    assert_eq!(s.known().renewals, 1);
    assert!(!call(&hub).await.1);
    assert_eq!(s.known().renewals, 1);
    // The first request without a token was the one that asked how to sign in.
    let refused = |r: &common::Recorded| r.header("authorization").is_none();
    assert_eq!(s.requests("/mcp").iter().filter(|r| refused(r)).count(), 1);
    hub.shutdown().await;
}

/// Until the service has got so many renewal tokens.
async fn renewals(s: &Service, n: usize) {
    while s.known().renewals < n {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

/// The new tokens cannot be stored: this window goes on with them, and the
/// others know that they cannot, until they can be stored again.
#[tokio::test]
async fn new_tokens_that_cannot_be_kept_are_used_here() {
    let s = Service::start(Ways::default());
    let cfg = config(&s);
    let dir = tempfile::tempdir().expect("tempdir");
    let all = sign_ins(&dir);
    let entry = signed_in(&cfg, None, None).await.expect("signed in");
    all.keep("tracker", &entry).expect("kept");
    let first = hub(&cfg, &all).await;
    let (file, aside) = (dir.path().join("secrets.age"), dir.path().join("aside"));
    s.ends_access();
    let answers = s.holds_tokens();
    let breaks = async {
        renewals(&s, 1).await;
        std::fs::rename(&file, &aside).expect("aside");
        std::fs::create_dir(&file).expect("in its place");
        drop(answers);
    };
    let ((said, failed), ()) = tokio::join!(call(&first), breaks);
    assert!(!failed, "{said}");
    std::fs::remove_dir(&file).expect("away");
    std::fs::rename(&aside, &file).expect("back");
    // The stored token is used up. Nobody sends it again.
    assert!(all.mark("tracker").expect("a mark").ended);
    let other = hub(&cfg, &sign_ins(&dir)).await;
    assert_eq!(why(&other), Some(Why::Ended));
    other.shutdown().await;
    // The next renewal is stored, and all is well again.
    s.ends_access();
    for _ in 0..2 {
        let (said, failed) = call(&first).await;
        assert!(!failed, "{said}");
    }
    let other = hub(&cfg, &sign_ins(&dir)).await;
    assert!(!call(&other).await.1);
    assert_eq!(s.known().renewals, 2);
    assert_eq!(s.known().reused, 0);
    other.shutdown().await;
    first.shutdown().await;
}

/// Where new tokens could not be stored, and the user does something about it
/// in another window: this one does not go on with its own, or even store
/// them in the place of the new sign-in.
#[tokio::test]
async fn a_new_sign_in_counts_more_than_tokens_that_were_not_kept() {
    let s = Service::start(Ways::default());
    let cfg = config(&s);
    let dir = tempfile::tempdir().expect("tempdir");
    let all = sign_ins(&dir);
    let entry = signed_in(&cfg, None, None).await.expect("signed in");
    all.keep("tracker", &entry).expect("kept");
    let hub = hub(&cfg, &all).await;
    let (file, aside) = (dir.path().join("secrets.age"), dir.path().join("aside"));
    s.ends_access();
    let answers = s.holds_tokens();
    let breaks = async {
        renewals(&s, 1).await;
        std::fs::rename(&file, &aside).expect("aside");
        std::fs::create_dir(&file).expect("in its place");
        drop(answers);
    };
    let ((said, failed), ()) = tokio::join!(call(&hub), breaks);
    assert!(!failed, "{said}");
    std::fs::remove_dir(&file).expect("away");
    std::fs::rename(&aside, &file).expect("back");

    let new = signed_in(&cfg, None, None).await.expect("signed in");
    all.keep("tracker", &new).expect("kept");
    let access = new.tokens.access.expose_secret().to_owned();
    // The service ends the older one with it, as some do.
    s.known().good.retain(|t| *t == access);
    let (said, failed) = call(&hub).await;
    assert!(!failed && said.contains(&access), "{said}");
    let kept = all.load("tracker", &s.url()).expect("read").expect("kept");
    assert_eq!(kept.tokens.access.expose_secret(), access);
    assert_eq!(s.known().renewals, 1);
    // To sign out is meant for every window.
    all.forget("tracker").expect("forgotten");
    assert!(call(&hub).await.1);
    assert_eq!(why(&hub), Some(Why::Ended));
    hub.shutdown().await;
}

/// The call is cancelled and the window closes while the service answers: the
/// old tokens are used up, so the new ones have to be kept all the same.
#[tokio::test]
async fn a_window_that_closes_keeps_the_new_token() {
    let s = Service::start(Ways::default());
    let cfg = config(&s);
    let dir = tempfile::tempdir().expect("tempdir");
    let all = sign_ins(&dir);
    let entry = signed_in(&cfg, None, None).await.expect("signed in");
    all.keep("tracker", &entry).expect("kept");
    let first = hub(&cfg, &all).await;
    s.ends_access();
    let answers = s.holds_tokens();
    tokio::select! {
        _ = call(&first) => panic!("it was to be cancelled"),
        () = renewals(&s, 1) => {}
    }
    let service = async {
        // Who does not wait for it is gone by then.
        tokio::time::sleep(Duration::from_millis(100)).await;
        drop(answers);
    };
    tokio::join!(first.shutdown(), service);
    let kept = all.load("tracker", &s.url()).expect("read").expect("kept");
    let access = kept.tokens.access.expose_secret().to_owned();
    assert_eq!(s.known().good, [access]);
    let second = hub(&cfg, &all).await;
    assert!(!call(&second).await.1);
    assert_eq!(s.known().reused, 0);
    second.shutdown().await;
}

#[tokio::test]
async fn only_a_refused_renewal_asks_for_a_new_sign_in() {
    let s = Service::start(Ways::default());
    let cfg = config(&s);
    let dir = tempfile::tempdir().expect("tempdir");
    let all = sign_ins(&dir);
    let entry = signed_in(&cfg, None, None).await.expect("signed in");
    all.keep("tracker", &entry).expect("kept");
    let hub = hub(&cfg, &all).await;
    s.ends_access();
    let busy = json!({"error": "temporarily_unavailable"});
    s.change(|w| w.refuses_tokens = Some((503, busy)));
    let (said, failed) = call(&hub).await;
    assert!(failed && said.contains("was not renewed"), "{said}");
    assert_eq!(why(&hub), None);
    assert!(!all.mark("tracker").expect("a mark").ended);
    // Later it can.
    s.change(|w| w.refuses_tokens = None);
    let (said, failed) = call(&hub).await;
    assert!(!failed, "{said}");
    // Now the service means it.
    s.ends_sign_in();
    let (said, failed) = call(&hub).await;
    assert!(failed && said.contains("has to sign in"), "{said}");
    assert_eq!(why(&hub), Some(Why::Ended));
    // The other windows and `termos mcp list` know it, too.
    assert!(all.mark("tracker").expect("a mark").ended);
    // A no is a no: the service is not asked again with each call.
    let asked = s.requests("/token").len();
    assert!(call(&hub).await.1);
    assert_eq!(s.requests("/token").len(), asked);
    hub.shutdown().await;
}

/// Some services forget the programs that registered. To say that later may
/// do would leave the user with a server that never works again.
#[tokio::test]
async fn who_is_forgotten_by_the_service_registers_anew() {
    let s = Service::start(Ways::default());
    let cfg = config(&s);
    let dir = tempfile::tempdir().expect("tempdir");
    let all = sign_ins(&dir);
    let entry = signed_in(&cfg, None, None).await.expect("signed in");
    all.keep("tracker", &entry).expect("kept");
    let hub = hub(&cfg, &all).await;
    s.ends_access();
    let unknown = json!({"error": "invalid_client"});
    s.change(|w| w.refuses_tokens = Some((401, unknown)));
    let (said, failed) = call(&hub).await;
    assert!(failed && said.contains("has to sign in"), "{said}");
    assert_eq!(why(&hub), Some(Why::Ended));
    hub.shutdown().await;
    // What `termos mcp login` begins with has no registration in it.
    let earlier = all.load_any("tracker").expect("read");
    assert!(earlier.is_none() && all.mark("tracker").is_none());
    s.change(|w| w.refuses_tokens = None);
    signed_in(&cfg, None, earlier).await.expect("signed in");
    assert_eq!(s.known().registered.len(), 2);
}

/// The service gives tokens, and the server takes none of them: each renewal
/// uses one up, and helps nobody.
#[tokio::test]
async fn a_server_that_takes_no_token_gets_one_renewal() {
    for challenges in [true, false] {
        let s = Service::start(Ways {
            challenges,
            ..Ways::default()
        });
        let cfg = config(&s);
        let dir = tempfile::tempdir().expect("tempdir");
        let all = sign_ins(&dir);
        let entry = signed_in(&cfg, None, None).await.expect("signed in");
        all.keep("tracker", &entry).expect("kept");
        let hub = hub(&cfg, &all).await;
        s.change(|w| w.takes_none = true);
        for _ in 0..3 {
            assert!(call(&hub).await.1);
            // The sign-in has not ended: its service has just renewed it.
            assert_eq!(why(&hub), Some(Why::NotTaken));
        }
        assert_eq!(s.known().renewals, 1);
        // When it comes to its senses, all is well again.
        s.change(|w| w.takes_none = false);
        assert!(!call(&hub).await.1);
        hub.shutdown().await;
    }
}

/// What is no answer to a request for tokens is not kept as a sign-in, and
/// not shown: it can have a token in it.
#[tokio::test]
async fn an_answer_without_a_usable_token_is_no_sign_in() {
    let s = Service::start(Ways::default());
    let cfg = config(&s);
    for (answer, says) in [
        (
            json!({"access_token": "a\nb-canary", "token_type": "Bearer"}),
            "no token that can be used",
        ),
        (
            json!({"access_token": "", "token_type": "Bearer"}),
            "no token that can be used",
        ),
        (json!("tok-canary"), "cannot be read"),
        (
            json!({"access_token": ["tok-canary"], "token_type": "Bearer"}),
            "cannot be read",
        ),
        (json!("x".repeat(2_000_000)), "more than 1 MB"),
    ] {
        s.change(|w| w.refuses_tokens = Some((200, answer)));
        let e = signed_in(&cfg, None, None).await.expect_err(says);
        let e = e.to_string();
        assert!(e.contains(says) && !e.contains("canary"), "{e}");
    }
}

/// The others are there after half a minute, and it is said which is not.
#[tokio::test]
async fn a_server_that_hangs_is_left_out() {
    let s = Service::start(Ways {
        needs_no_sign_in: true,
        hangs: true,
        ..Ways::default()
    });
    let dir = tempfile::tempdir().expect("tempdir");
    let all = sign_ins(&dir);
    // The time runs as fast as nothing happens.
    tokio::time::pause();
    let before = tokio::time::Instant::now();
    let hub = start(&config(&s), &all).await;
    assert!(before.elapsed() < Duration::from_secs(60));
    assert_eq!(hub.problems, ["MCP server tracker: it does not answer"]);
    let e = oauth::begin("tracker", &config(&s), None, None).await;
    let e = e.expect_err("no answer").to_string();
    assert!(e.contains("does not answer"), "{e}");
}

/// The words of a server that refuses are shown, and can repeat what it was
/// sent.
#[tokio::test]
async fn a_refusal_that_repeats_the_token_is_masked() {
    let s = Service::start(Ways::default());
    let cfg = config(&s);
    let dir = tempfile::tempdir().expect("tempdir");
    let all = sign_ins(&dir);
    let entry = signed_in(&cfg, None, None).await.expect("signed in");
    all.keep("tracker", &entry).expect("kept");
    s.change(|w| w.is_broken = true);
    let problems = start(&cfg, &all).await.problems;
    assert_eq!(problems.len(), 1);
    assert!(problems[0].contains("HTTP 400"), "{problems:?}");
    assert!(problems[0].contains("[redacted]"), "{problems:?}");
    assert!(!problems[0].contains("canary"), "{problems:?}");
}

/// Some give no renewal token, and some no hint in their 401.
#[tokio::test]
async fn a_sign_in_that_does_not_renew_ends() {
    let s = Service::start(Ways {
        gives_refresh: false,
        challenges: false,
        ..Ways::default()
    });
    let cfg = config(&s);
    let dir = tempfile::tempdir().expect("tempdir");
    let all = sign_ins(&dir);
    let before = hub(&cfg, &all).await;
    assert_eq!(why(&before), Some(Why::Never));
    // Once, not in both versions of MCP.
    assert_eq!(s.requests("/mcp").len(), 1);
    before.shutdown().await;
    let entry = signed_in(&cfg, None, None).await.expect("signed in");
    all.keep("tracker", &entry).expect("kept");
    let mark = all.mark("tracker").expect("a mark");
    assert!(!mark.renews && mark.until.is_some(), "{mark:?}");
    let hub = hub(&cfg, &all).await;
    assert!(!call(&hub).await.1);
    s.ends_access();
    assert!(call(&hub).await.1);
    assert_eq!(why(&hub), Some(Why::Ended));
    hub.shutdown().await;
}

#[tokio::test]
async fn more_rights_are_named() {
    let s = Service::start(Ways::default());
    let cfg = config(&s);
    let dir = tempfile::tempdir().expect("tempdir");
    let all = sign_ins(&dir);
    let entry = signed_in(&cfg, None, None).await.expect("signed in");
    all.keep("tracker", &entry).expect("kept");
    let hub = hub(&cfg, &all).await;
    s.change(|w| w.wants_scope = Some("issues:write"));
    assert!(call(&hub).await.1);
    assert_eq!(why(&hub), Some(Why::Scope("issues:write".into())));
    assert_eq!(s.known().renewals, 0);
    hub.shutdown().await;
}

/// With a key nobody is sent to a page, also when the server does not take it.
#[tokio::test]
async fn a_key_is_no_sign_in() {
    let s = Service::start(Ways::default());
    s.known().good.push("static-canary".into());
    let mut cfg = config(&s);
    cfg.key = Some(SecretRef::parse("keyring:tracker").expect("ref"));
    cfg.key_scheme = Some("Token".into());
    let names = ["tracker".to_owned()];
    let configs = [(names[0].clone(), cfg.clone())].into();
    let caps = termos_ai::sandbox::Capabilities::none();
    let here = std::env::temp_dir();
    let launch = Launch {
        caps: &caps,
        mode: SandboxMode::Off,
        helper: None,
        workspace: &here,
        hidden: &[],
        asks: None,
        sign_ins: None,
    };
    let keys = [("tracker".to_owned(), text("static-canary"))].into();
    let hub = Hub::start(&names, &configs, &keys, &launch).await;
    assert_eq!(hub.problems, Vec::<String>::new());
    let sent = s.requests("/mcp").remove(0);
    assert_eq!(sent.header("authorization"), Some("Token static-canary"));
    s.ends_access();
    let (said, failed) = call(&hub).await;
    assert!(failed && said.contains("does not take its key"), "{said}");
    assert!(hub.signed_out().is_empty());
    hub.shutdown().await;
    let hub = Hub::start(&names, &configs, &keys, &launch).await;
    assert_eq!(hub.problems.len(), 1);
    assert!(hub.problems[0].contains("did not take the key"), "{hub:?}");
    assert!(hub.signed_out().is_empty());
    let e = oauth::begin("tracker", &cfg, None, None).await;
    let e = e.expect_err("a key").to_string();
    assert!(e.contains("has a `key`"), "{e}");
}

/// A token is for the address in the config, whatever that address says.
#[tokio::test]
async fn a_token_does_not_follow_a_redirect() {
    let elsewhere = Service::start(Ways::default());
    let s = Service::start(Ways::default());
    let cfg = config(&s);
    let dir = tempfile::tempdir().expect("tempdir");
    let all = sign_ins(&dir);
    let entry = signed_in(&cfg, None, None).await.expect("signed in");
    all.keep("tracker", &entry).expect("kept");
    s.change(|w| w.sends_to = Some(elsewhere.url()));
    start(&cfg, &all).await.shutdown().await;
    let got = elsewhere.server.requests();
    assert!(!got.is_empty());
    let canary = |r: &common::Recorded| format!("{r:?}").contains("canary");
    assert!(!got.iter().any(canary), "{got:?}");
}

#[tokio::test]
async fn another_address_finds_no_token() {
    let (old, new) = (
        Service::start(Ways::default()),
        Service::start(Ways::default()),
    );
    let dir = tempfile::tempdir().expect("tempdir");
    let all = sign_ins(&dir);
    let entry = signed_in(&config(&old), None, None).await;
    all.keep("tracker", &entry.expect("signed in"))
        .expect("kept");
    let hub = hub(&config(&new), &all).await;
    assert_eq!(why(&hub), Some(Why::Never));
    assert!(all.load("tracker", &new.url()).expect("read").is_none());
    let sent = new.requests("/mcp");
    assert!(!sent.is_empty());
    assert!(sent.iter().all(|r| r.header("authorization").is_none()));
    hub.shutdown().await;
}

#[tokio::test]
async fn signing_out_tells_the_service() {
    let s = Service::start(Ways::default());
    let dir = tempfile::tempdir().expect("tempdir");
    let all = sign_ins(&dir);
    let entry = signed_in(&config(&s), None, None).await.expect("signed in");
    all.keep("tracker", &entry).expect("kept");
    assert_eq!(oauth::revoke(&entry).await, Ok(true));
    assert_eq!(s.known().revoked, ["refresh_token", "access_token"]);
    assert!(s.known().good.is_empty());
    assert!(all.forget("tracker").expect("forgotten"));
    assert!(all.mark("tracker").is_none());
    assert!(!all.forget("tracker").expect("gone already"));
    // One that has no address for it.
    s.change(|w| w.revokes = false);
    let entry = signed_in(&config(&s), None, None).await.expect("signed in");
    assert_eq!(oauth::revoke(&entry).await, Ok(false));
}

/// Over http nobody on the way may read the tokens, and with a proxy there is
/// somebody on the way.
#[test]
fn a_server_on_this_computer_is_not_asked_through_a_proxy() {
    let asked = behind_a_proxy(
        "a_server_on_this_computer_is_not_asked_through_a_proxy",
        || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");
            rt.block_on(async {
                let s = Service::start(Ways::default());
                let cfg = config(&s);
                let entry = signed_in(&cfg, None, None).await.expect("signed in");
                let dir = tempfile::tempdir().expect("tempdir");
                let all = sign_ins(&dir);
                all.keep("tracker", &entry).expect("kept");
                let hub = hub(&cfg, &all).await;
                s.ends_access();
                let (said, failed) = call(&hub).await;
                assert!(!failed, "{said}");
                hub.shutdown().await;
                assert_eq!(oauth::revoke(&entry).await, Ok(true));
            });
        },
    );
    assert_eq!(asked.unwrap_or_default(), Vec::<String>::new());
}
