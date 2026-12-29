// SPDX-License-Identifier: GPL-3.0-or-later
//! The wall around a sandbox's network (D-168), from inside: with the real
//! sandbox and the real helper, and for the harness with a stand-in for
//! `claude`. What the proxy does with requests is tested in
//! `termos-ai/tests/wall.rs`.
//!
//! The harness's half not as root, who gets no sandbox around Claude Code.
#![cfg(target_os = "linux")]

mod common;
#[path = "common/claude.rs"]
mod fixture;

use std::collections::BTreeMap;
use std::io::{ErrorKind, Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::os::linux::net::SocketAddrExt as _;
use std::os::unix::net::{SocketAddr as UnixAddr, UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;
use termos_ai::sandbox::around::{self, Cli};
use termos_ai::sandbox::{self, Capabilities, Landlock, Spec};
use termos_ai::wall::next::Next;
use termos_ai::wall::{self, Computer, Door, Endpoint, Found, Mode, Nobody, Rules, lists};
use termos_core::hosts::HostRule;

use fixture::{Fixture, PLAIN, TERMOS, UNDO, usable, with};

/// A server on this computer that answers each connection's first bytes with
/// `answer`, and keeps them.
struct Server {
    at: SocketAddr,
    got: Arc<Mutex<Vec<String>>>,
}

impl Server {
    fn new(answer: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let at = listener.local_addr().expect("addr");
        let got = Arc::new(Mutex::new(Vec::new()));
        let all = Arc::clone(&got);
        std::thread::spawn(move || {
            for s in listener.incoming() {
                let (mut s, all) = (s.expect("a connection"), Arc::clone(&all));
                std::thread::spawn(move || {
                    let mut buf = [0; 4096];
                    while let Ok(n @ 1..) = s.read(&mut buf) {
                        let text = String::from_utf8_lossy(&buf[..n]).into_owned();
                        all.lock().expect("lock").push(text);
                        if s.write_all(answer.as_bytes()).is_err() {
                            return;
                        }
                    }
                });
            }
        });
        Self { at, got }
    }

    fn got(&self) -> Vec<String> {
        self.got.lock().expect("lock").clone()
    }
}

/// What a proxy says to `CONNECT`.
const YES: &str = "HTTP/1.1 200 OK\r\n\r\n";

/// Does what `$WALL_DO` says and prints what came of it: in each line a name, a
/// verb and what it is about.
#[test]
#[ignore = "runs inside the sandbox of the others"]
fn inside() {
    let answer = |verb: &str, what: &str| -> String {
        let of = |r: std::io::Result<()>| match r {
            Ok(()) => "yes".to_owned(),
            Err(e) => format!("{:?}", e.kind()),
        };
        match verb {
            // The number of the wall's answer.
            "ask" => {
                let proxy = std::env::var("https_proxy").expect("a proxy");
                let at = proxy.strip_prefix("http://").expect("http");
                let mut s = TcpStream::connect(at).expect("the wall");
                write!(s, "CONNECT {what} HTTP/1.1\r\n\r\n").expect("write");
                let mut buf = [0; 12];
                s.read_exact(&mut buf).expect("an answer");
                String::from_utf8_lossy(&buf[9..]).into_owned()
            }
            // What a server there says first.
            "talk" => match TcpStream::connect(what) {
                Err(e) => format!("{:?}", e.kind()),
                Ok(mut s) => {
                    s.write_all(b"hello").expect("write");
                    let mut buf = [0; 5];
                    s.read_exact(&mut buf).expect("an answer");
                    String::from_utf8_lossy(&buf).into_owned()
                }
            },
            "tcp" => of(what
                .parse()
                .map_err(std::io::Error::other)
                .and_then(|a| TcpStream::connect_timeout(&a, Duration::from_secs(10)))
                .map(drop)),
            "udp" => {
                let s = UdpSocket::bind("0.0.0.0:0").expect("bind");
                of(s.send_to(b"CANARY", what).map(drop))
            }
            "doorway" => {
                let at = std::env::var("WALL_AT").expect("$WALL_AT");
                of(UnixStream::connect(at).map(drop))
            }
            "unix" => of(UnixStream::connect(what).map(drop)),
            "abstract" => {
                let name = UnixAddr::from_abstract_name(what).expect("a name");
                of(UnixStream::connect_addr(&name).map(drop))
            }
            "bind" => of(TcpListener::bind(what).map(drop)),
            "interfaces" => {
                let all = std::fs::read_to_string("/proc/net/dev").expect("read");
                let names = all.lines().filter_map(|l| l.split_once(':'));
                names.map(|(n, _)| n.trim()).collect::<Vec<_>>().join(",")
            }
            // Of this process and of the first one.
            "sockets" => {
                let count = |of: &str| {
                    let all = std::fs::read_dir(format!("/proc/{of}/fd"));
                    let all = all.into_iter().flatten().flatten();
                    let links = all.filter_map(|e| std::fs::read_link(e.path()).ok());
                    links
                        .filter(|l| l.to_string_lossy().starts_with("socket:"))
                        .count()
                };
                (count("self") + count("1")).to_string()
            }
            "env" => {
                let all = std::env::vars().filter(|(k, v)| k != "WALL_DO" && v.contains(what));
                all.map(|(k, _)| k).collect::<Vec<_>>().join(",") + "."
            }
            // The same in a sandbox in here: as it is, and with a socket that
            // leads to the wall, as Claude Code's own has it.
            "nested" => {
                let proxy = std::env::var("https_proxy").expect("a proxy");
                let at = proxy.strip_prefix("http://").expect("http").to_owned();
                let _ = std::fs::remove_file("/tmp/way");
                let l = UnixListener::bind("/tmp/way").expect("bind");
                std::thread::spawn(move || {
                    for s in l.incoming() {
                        let mut s = s.expect("a connection");
                        let mut out = TcpStream::connect(&at).expect("the wall");
                        let mut ask = [0; 512];
                        let n = s.read(&mut ask).expect("read");
                        out.write_all(&ask[..n]).expect("write");
                        let mut buf = [0; 12];
                        out.read_exact(&mut buf).expect("an answer");
                        s.write_all(&buf).expect("write");
                    }
                });
                let me = std::env::current_exe().expect("this test");
                let out = Command::new("bwrap")
                    .args([
                        "--unshare-user",
                        "--unshare-net",
                        "--unshare-pid",
                        "--dev-bind",
                        "/",
                        "/",
                        "--",
                    ])
                    .arg(me)
                    .args(["--exact", "inside", "--ignored", "--nocapture"])
                    .env(
                        "WALL_DO",
                        format!("straight tcp {}\nthrough way {what}", &proxy[7..]),
                    )
                    .output()
                    .expect("bwrap");
                let said = answers(&String::from_utf8_lossy(&out.stdout));
                assert_eq!(said.len(), 2, "{out:?}");
                format!("{} {}", said["straight"], said["through"])
            }
            "way" => {
                let mut s = UnixStream::connect("/tmp/way").expect("connect");
                // At once: the other end reads once.
                let ask = format!("CONNECT {what} HTTP/1.1\r\n\r\n");
                s.write_all(ask.as_bytes()).expect("write");
                let mut buf = [0; 12];
                s.read_exact(&mut buf).expect("an answer");
                String::from_utf8_lossy(&buf[9..]).into_owned()
            }
            _ => panic!("{verb}"),
        }
    };
    let all = std::env::var("WALL_DO").expect("$WALL_DO");
    for line in all.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let (name, rest) = line.split_once(' ').expect("a name");
        let (verb, what) = rest.split_once(' ').unwrap_or((rest, ""));
        println!("\nwall-{name} {}", answer(verb, what));
    }
}

fn answers(said: &str) -> BTreeMap<String, String> {
    let all = said.lines().filter_map(|l| l.strip_prefix("wall-"));
    let all = all.map(|l| l.split_once(' ').expect("an answer"));
    all.map(|(a, b)| (a.to_owned(), b.to_owned())).collect()
}

/// A folder with what a run in the sandbox needs.
struct Place {
    _dir: tempfile::TempDir,
    top: PathBuf,
}

impl Place {
    /// `None` where there is no sandbox at all.
    fn new() -> Option<(Self, Capabilities)> {
        let caps = sandbox::probe_now(Some(Path::new(TERMOS)));
        let works = caps.bwrap.is_some() && caps.masks;
        let must = std::env::var_os("TERMOS_REQUIRE_SANDBOX").is_some();
        assert!(works || !must, "no sandbox here: {caps:?}");
        if !works {
            eprintln!("skipped: no bubblewrap");
            return None;
        }
        let dir = tempfile::Builder::new()
            .prefix("termos-wall-")
            .tempdir_in("/var/tmp")
            .expect("tempdir");
        let top = dir.path().canonicalize().expect("path");
        // Where the product has them, too: other tests' sandboxes hide it.
        for d in ["work", "run/claude-box"] {
            std::fs::create_dir_all(top.join(d)).expect("mkdir");
        }
        Some((Self { _dir: dir, top }, caps))
    }

    fn runs(&self) -> PathBuf {
        self.top.join("run/claude-box")
    }

    /// Does `what` ([`inside`]) in a sandbox of its own with these rules. Again
    /// when that did not start: a socket of another test, which is to be hidden,
    /// can go at that moment.
    async fn run(
        &self,
        caps: &Capabilities,
        rules: impl Fn() -> Rules,
        what: &str,
    ) -> (Answers, Found) {
        let mut out = self.once(caps, rules(), what).await;
        for _ in 0..4 {
            if String::from_utf8_lossy(&out.0.stderr).contains(around::STARTED) {
                break;
            }
            out = self.once(caps, rules(), what).await;
        }
        assert!(out.0.status.success(), "{out:?}");
        let said = answers(&String::from_utf8_lossy(&out.0.stdout));
        (Answers(said), out.1)
    }

    async fn once(&self, caps: &Capabilities, rules: Rules, what: &str) -> (Output, Found) {
        let run = tempfile::tempdir_in(self.runs()).expect("tempdir");
        let endpoint = Endpoint::bind(run.path(), &rules.doors).expect("bind");
        let spec = self.spec(&endpoint, true);
        let me = std::env::current_exe().expect("this test");
        let argv = [
            &me.display().to_string(),
            "--exact",
            "inside",
            "--ignored",
            "--nocapture",
        ]
        .map(str::to_owned);
        let cli = Cli { headless: true };
        let line = around::wrap_cli(&spec, &[], caps, Path::new(TERMOS), cli, &argv);
        let line = line.expect("wrapped");
        let mut c = Command::new(&line[0]);
        c.args(&line[1..])
            .envs(wall::variables(endpoint.port()))
            .env("WALL_DO", what)
            .env("WALL_AT", run.path().join("wall"));
        let wall = wall::serve(endpoint, rules, Arc::new(Nobody), Arc::new(Computer));
        let out = tokio::task::spawn_blocking(move || c.output().expect("bwrap"));
        (out.await.expect("joined"), wall.found())
    }

    fn spec(&self, endpoint: &Endpoint, hide_sockets: bool) -> Spec {
        Spec {
            workspace: self.top.join("work"),
            writable: Vec::new(),
            readable: Vec::new(),
            hidden: vec![self.top.join("run")],
            hide_sockets,
            network: endpoint.network(),
            cwd: self.top.join("work"),
            keep_env: true,
            git_writable: false,
        }
    }
}

struct Answers(BTreeMap<String, String>);

impl Answers {
    fn are(&self, want: &[(&str, &str)]) {
        for (name, answer) in want {
            let got = self.0.get(*name).map(String::as_str);
            assert_eq!(got, Some(*answer), "{name}: {:?}", self.0);
        }
        assert_eq!(self.0.len(), want.len(), "{:?}", self.0);
    }
}

/// `users` as `claude-hosts`, all names by way of the proxy `next`.
fn rules(users: &[&str], doors: &[SocketAddr], next: Option<&Server>) -> Rules {
    let at = next.map(|s| format!("http://{}", s.at));
    let door = |to: &SocketAddr| Door {
        inside: *to,
        outside: vec![*to],
    };
    Rules {
        own: lists::CLAUDE,
        users: users
            .iter()
            .map(|h| HostRule::parse(h).expect("a rule"))
            .collect(),
        doors: doors.iter().map(door).collect(),
        mode: Mode::Listed,
        next: Next::of(&|n| (n == "https_proxy").then(|| at.clone().map(Into::into))?)
            .expect("usable"),
    }
}

#[tokio::test]
async fn nothing_leaves_but_through_the_wall() {
    let Some((place, caps)) = Place::new() else {
        return;
    };
    let (server, proxy) = (Server::new("HELLO"), Server::new(YES));
    let udp = UdpSocket::bind("127.0.0.1:0").expect("bind");
    udp.set_nonblocking(true).expect("nonblocking");
    let file = place.top.join("l.sock");
    let name = place.top.display().to_string();
    let _listeners = [
        UnixListener::bind(&file).expect("bind"),
        UnixListener::bind_addr(&UnixAddr::from_abstract_name(&name).expect("a name"))
            .expect("bind"),
    ];
    let what = format!(
        "allowed ask a.example:443\nother ask b.example:443\nhere ask {tcp}\n\
         tcp tcp {tcp}\nudp udp {udp}\nunix unix {file}\nabstract abstract {name}\n\
         outside tcp 192.0.2.1:443\ndns udp 192.0.2.1:53\ninterfaces interfaces",
        tcp = server.at,
        udp = udp.local_addr().expect("addr"),
        file = file.display(),
    );
    let (got, found) = place
        .run(&caps, || rules(&["a.example"], &[], Some(&proxy)), &what)
        .await;
    got.are(&[
        ("allowed", "200"),
        ("other", "403"),
        ("here", "403"),
        ("tcp", "ConnectionRefused"),
        // Into its own network, where nobody listens.
        ("udp", "yes"),
        ("unix", "ConnectionRefused"),
        ("abstract", "ConnectionRefused"),
        ("outside", "NetworkUnreachable"),
        ("dns", "NetworkUnreachable"),
        ("interfaces", "lo"),
    ]);
    assert!(server.got().is_empty());
    let heard = udp.recv(&mut [0; 64]).map_err(|e| e.kind());
    assert_eq!(heard, Err(ErrorKind::WouldBlock));
    assert_eq!(found.refused, [("b.example".into(), 1)]);
    assert_eq!(proxy.got().len(), 1);
}

/// With the helper gone, and with the helper as the sandbox's process 1, as it
/// is where Landlock does not guard that.
#[tokio::test]
async fn the_doorway_is_shut_when_the_program_begins() {
    let Some((place, caps)) = Place::new() else {
        return;
    };
    for landlock in [caps.landlock, Landlock::None] {
        let caps = Capabilities {
            landlock,
            ..caps.clone()
        };
        let what = "again doorway\nport bind 127.0.0.1:61080\nevery bind 0.0.0.0:61080\n\
                    own bind 127.0.0.1:61081\nsockets sockets\nstill ask b.example:443";
        let (got, _) = place.run(&caps, || rules(&[], &[], None), what).await;
        got.are(&[
            ("again", "ConnectionRefused"),
            ("port", "AddrInUse"),
            ("every", "AddrInUse"),
            ("own", "yes"),
            ("sockets", "0"),
            ("still", "403"),
        ]);
    }
    let left = std::fs::read_dir(place.runs()).expect("read");
    assert_eq!(left.count(), 0);
}

/// Nobody serves it: the program must not begin, neither without its network
/// nor with another one.
#[test]
fn without_a_wall_the_program_does_not_begin() {
    let Some((place, caps)) = Place::new() else {
        return;
    };
    let run = place.runs().join("one");
    std::fs::create_dir(&run).expect("mkdir");
    let endpoint = Endpoint::bind(&run, &[]).expect("bind");
    let spec = place.spec(&endpoint, false);
    let argv = ["touch".to_owned(), "made".into()];
    let cli = Cli { headless: true };
    let line = || {
        let line = around::wrap_cli(&spec, &[], &caps, Path::new(TERMOS), cli, &argv);
        line.expect("wrapped")
    };
    let start = |line: &[String]| {
        let out = Command::new(&line[0]).args(&line[1..]).output();
        out.expect("bwrap")
    };
    // To see whether it works nothing is handed over; the program runs.
    let mut trial = line();
    sandbox::as_trial(&mut trial);
    assert!(start(&trial).status.success());
    let made = place.top.join("work/made");
    std::fs::remove_file(&made).expect("it was made");

    // Somebody who ended before it came: the file is still there.
    let line = line();
    let (kept, wall) = (run.join("kept"), run.join("wall"));
    std::fs::hard_link(&wall, &kept).expect("link");
    drop(endpoint);
    std::fs::rename(&kept, &wall).expect("mv");
    let out = start(&line);
    let said = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(!out.status.success(), "{said}");
    assert!(
        said.contains("the way out through TermOS cannot be made"),
        "{said}"
    );
    assert!(!said.contains(around::STARTED), "{said}");
    assert!(!made.exists());
}

#[tokio::test]
async fn two_boxes_do_not_share_a_wall() {
    let Some((place, caps)) = Place::new() else {
        return;
    };
    let proxy = Server::new(YES);
    let what = "a ask a.example:443\nb ask b.example:443\nport env :61080";
    let run = |host: &'static str| place.run(&caps, || rules(&[host], &[], Some(&proxy)), what);
    let ((a, _), (b, _)) = tokio::join!(run("a.example"), run("b.example"));
    for (got, answers) in [(a, ["200", "403"]), (b, ["403", "200"])] {
        assert_eq!([&got.0["a"], &got.0["b"]], answers);
        assert!(
            got.0["port"].contains("HTTPS_PROXY"),
            "the same: {:?}",
            got.0
        );
    }
}

#[tokio::test]
async fn a_door_is_one_port() {
    let Some((place, caps)) = Place::new() else {
        return;
    };
    let (server, other) = (Server::new("HELLO"), Server::new("OTHER"));
    let what = format!("door talk {}\nother tcp {}", server.at, other.at);
    let (got, _) = place
        .run(&caps, || rules(&[], &[server.at], None), &what)
        .await;
    got.are(&[("door", "HELLO"), ("other", "ConnectionRefused")]);
    assert_eq!(server.got(), ["hello"]);
}

/// As Claude Code's own has it for its commands.
#[tokio::test]
async fn a_sandbox_inside_goes_through_both() {
    if termos_core::paths::current_uid() == 0 {
        eprintln!("skipped: without its rights root can make no sandbox in there");
        return;
    }
    let Some((place, caps)) = Place::new() else {
        return;
    };
    let proxy = Server::new(YES);
    let what = "good nested a.example:443\nbad nested b.example:443";
    let (got, _) = place
        .run(&caps, || rules(&["a.example"], &[], Some(&proxy)), what)
        .await;
    got.are(&[
        ("good", "ConnectionRefused 200"),
        ("bad", "ConnectionRefused 403"),
    ]);
}

// The harness.

/// A line of the stand-in's script that does `what` ([`inside`]) and reports
/// it.
fn does(what: &str) -> String {
    let me = std::env::current_exe().expect("this test");
    format!(
        "WALL_DO='{what}' '{}' --exact inside --ignored --nocapture | grep '^wall-' >> \"$acc/report\"\n",
        me.display()
    )
}

fn proxied(f: &mut Fixture, by: &Server) {
    let url = format!("http://me:CANARY@{}", by.at);
    f.env.push(("https_proxy".into(), url));
}

#[test]
fn a_refused_address_is_in_the_log() {
    if !usable() {
        return;
    }
    let proxy = Server::new(YES);
    let mut f = Fixture::new(
        &with("claude-hosts = [\"a.example\"]"),
        &does(
            "good ask a.example:443\nbad ask b.example:443\nagain ask b.example:443\n\
             port ask c.example:8443\nquiet ask downloads.claude.ai:443\nsecret env CANARY\n\
             straight env corp.example",
        ),
    );
    proxied(&mut f, &proxy);
    for name in ["CARGO_HTTP_PROXY", "npm_config_https_proxy"] {
        f.env.push((name.into(), "http://corp.example:1".into()));
    }
    let (ok, said) = f.run(&["coding", "review"]);
    assert!(ok, "{said}");
    for (name, answer) in [
        ("good", "200"),
        ("bad", "403"),
        ("port", "403"),
        ("quiet", "403"),
        ("secret", "."),
        ("straight", "."),
    ] {
        assert_eq!(f.report(&format!("wall-{name}")), answer, "{name}");
    }
    // For the company's proxy alone: "me:CANARY".
    let got = proxy.got();
    assert_eq!(got.len(), 2, "{got:?}");
    assert!(got[0].contains("\r\nProxy-Authorization: Basic bWU6Q0FOQVJZ\r\n"));

    let starts = "Claude Code reaches only what it needs and what you allowed";
    let refused = "refused: b.example (2 times), c.example:8443. If a task needs them, add to \
                   claude-hosts under [harness]: \"b.example\", \"c.example:8443\". Its commands \
                   may then go there too";
    assert_eq!(said.matches(starts).count(), 2, "{said}");
    assert_eq!(said.matches(refused).count(), 2, "{said}");
    // It could be the user's own hook that needs it, so by its name.
    let quiet = termos_harness::claude_box::network::QUIET.to_owned() + "downloads.claude.ai.";
    assert_eq!(said.matches(&quiet).count(), 1, "once a plan: {said}");
    assert!(!said.contains("CANARY"), "{said}");
    // And in the plan's record.
    let grep = f.command("grep");
    let logs = f.home.join(".local/state/termos");
    let all = { grep }
        .args(["-rhF", "refused: b.example (2 times)"])
        .arg(logs)
        .output();
    let all = String::from_utf8_lossy(&all.expect("grep").stdout).into_owned();
    assert!(all.lines().count() >= 2, "{all}");

    // Its settings files could say something else, so these win over them; and
    // the agent is told.
    let args = f.account("args");
    let settings = args.lines().skip_while(|l| *l != "--settings").nth(1);
    let v: serde_json::Value = serde_json::from_str(settings.expect("settings")).expect("JSON");
    assert_eq!(v["env"]["HTTPS_PROXY"], "http://127.0.0.1:61080");
    assert_eq!(v["env"]["https_proxy"], "http://127.0.0.1:61080");
    assert!(
        f.account("prompt")
            .contains("The network is limited to these hosts: a.example.")
    );
    assert_eq!(f.copies(), 0, "nor a doorway");
}

/// Else whoever is refused an address ends early, and gets them all.
#[test]
fn a_refusal_does_not_open_the_box() {
    if !usable() {
        return;
    }
    let ask = does("bad ask b.example:443");
    let no_sandbox = json!({"type": "result", "subtype": "error_during_execution", "is_error": true,
        "result": null, "errors": ["Sandbox required but unavailable: the fixture"]});
    let cannot_run = "echo 'termos sandbox-exec: cannot run x' >&2; sleep 0.3; exit 1";
    let first = "[ \"$(wc -l < \"$acc/starts\")\" = 1 ]";
    for (what, named) in [
        // Of an earlier run of the same task, too; and when there is no box
        // for the next one.
        (
            format!("if {first}; then {ask}{cannot_run}; fi; exit 1"),
            "b.example",
        ),
        (
            format!("{ask}: > \"$acc/broken\"; {cannot_run}"),
            "b.example",
        ),
        (
            format!("{ask}echo 'no such thing' >&2; exit 1"),
            "b.example",
        ),
        (format!("{ask}{cannot_run}"), "b.example"),
        (
            format!("{ask}printf '%s\\n' '{no_sandbox}'; exit 1"),
            "b.example",
        ),
    ] {
        let f = Fixture::new(PLAIN, "say began yes\n");
        f.tool("socat", "exit 0\n");
        f.tool(
            "bwrap",
            "[ -e \"$HOME/.claude/broken\" ] && exit 1\nPATH=/usr/bin:/bin:/usr/local/bin exec bwrap \"$@\"\n",
        );
        f.claude("2.1.358", &format!("in_box || say outside yes\n{what}"));
        let (ok, said) = f.run(&["coding"]);
        assert!(!ok, "{said}");
        assert!(!f.account("report").contains("outside"), "{what}: {said}");
        let why = format!(
            "It is not run without the sandbox: these addresses were refused in it: {named}"
        );
        assert!(said.contains(&why), "{what}: {said}");
        assert!(
            !said.contains("Claude Code runs without TermOS's"),
            "{said}"
        );
    }
}

/// A socket that is hidden goes, with its folder, just before bubblewrap comes
/// to it: with `auto` the network would be open for that.
#[test]
fn a_socket_that_goes_does_not_open_the_network() {
    if !usable() {
        return;
    }
    // Of the trials, and of the runs. A socket of another test can really go,
    // so one try is left for that, and all of it may begin again. Where it goes
    // on, an agent in another sandbox can be doing that: then there is no task,
    // not one without the sandbox.
    for (which, fails, tries, starts) in [
        ("--wall-try", 3, 4..=9, true),
        ("--wall", 3, 4..=9, true),
        ("--wall-try", 99, 5..=5, false),
        ("--wall", 99, 5..=5, false),
    ] {
        let f = Fixture::new(PLAIN, "in_box && say boxed yes\n");
        f.tool(
            "bwrap",
            &format!(
                "case \" $* \" in *' {which} '*) echo x >> \"$HOME/tries\"\n\
                 [ $(wc -l < \"$HOME/tries\") -gt {fails} ] || {{ echo \"bwrap: Can't mkdir parents for /a/new.sock: Read-only file system\" >&2; exit 1; }};; esac\n\
                 PATH=/usr/bin:/bin:/usr/local/bin exec bwrap \"$@\"\n"
            ),
        );
        let (ok, said) = f.run(&["review"]);
        assert_eq!(ok, starts, "{said}");
        assert_eq!(f.starts(), usize::from(starts), "{said}");
        let count = std::fs::read_to_string(f.home.join("tries")).expect("tries");
        let count = count.lines().count();
        assert!(tries.contains(&count), "{which}, {count}: {said}");
        if starts {
            assert_eq!(f.report("boxed"), "yes", "{said}");
        }
        assert!(!said.contains("network is not limited"), "{said}");
        let why = "not run without the sandbox: each time something that it hides went";
        assert_eq!(said.contains(why), !starts, "{which}: {said}");
    }
}

/// Whose proxy counts: that of TermOS and of the user's account, never the
/// project's.
#[test]
fn the_users_proxy_is_the_next_one() {
    if !usable() {
        return;
    }
    let (theirs, projects) = (Server::new(YES), Server::new(YES));
    let settings =
        |s: &Server| json!({"env": {"HTTPS_PROXY": format!("http://{}", s.at)}}).to_string();
    let mut f = Fixture::new(
        &with("claude-hosts = [\"a.example\"]"),
        &does("good ask a.example:443"),
    );
    // Overwritten by the account's.
    f.env
        .push(("HTTPS_PROXY".into(), "http://127.0.0.1:9".into()));
    f.write(&f.home.join(".claude/settings.json"), &settings(&theirs));
    f.write(
        &f.project.join(".claude/settings.json"),
        &settings(&projects),
    );
    f.git(&["add", "-A"]);
    f.git(&["commit", "-qm", "settings"]);
    let trust = f.command(TERMOS).args(["trust", "--yes"]).output();
    assert!(trust.expect("termos").status.success());
    let (ok, said) = f.run(&["review"]);
    assert!(ok, "{said}");
    assert_eq!(f.report("wall-good"), "200");
    assert_eq!((theirs.got().len(), projects.got().len()), (1, 0), "{said}");
    let args = f.account("args");
    assert!(
        !args.contains("--setting-sources"),
        "its settings count: {args}"
    );
}

/// The box is there all the same, and the log does not claim more.
#[test]
fn without_a_way_out_the_network_is_open_or_there_is_no_task() {
    if !usable() {
        return;
    }
    let server = Server::new("HELLO");
    let company = json!({"env": {"HTTPS_PROXY": "http://corp.example:3128"}}).to_string();
    for (sent, proxy, why) in [
        (
            Some(company),
            "",
            "your company's settings for Claude Code name a proxy",
        ),
        (
            None,
            "socks5://me:CANARY@corp.example",
            "ALL_PROXY names a `socks5://` proxy, and TermOS goes on through `http://` ones only",
        ),
        // The box starts, but not with this.
        (None, "", "it does not start here (the fixture says no)"),
    ] {
        for (more, network) in [
            ("claude-box = \"auto\"", Some(true)),
            ("claude-box = \"required\"", None),
            (
                "claude-box = \"required\"\nclaude-network = \"open\"",
                Some(false),
            ),
        ] {
            let what = format!(
                "in_box && say boxed yes\n{}",
                does(&format!("tcp tcp {}", server.at))
            );
            let mut f = Fixture::new(&with(more), &what);
            f.env.push(("ALL_PROXY".into(), proxy.into()));
            if why.contains("the fixture") {
                f.tool(
                    "bwrap",
                    "case \" $* \" in *' --wall-try '*) echo 'bwrap: the fixture says no' >&2; exit 1;; esac\n\
                     PATH=/usr/bin:/bin:/usr/local/bin exec bwrap \"$@\"\n",
                );
            }
            if let Some(text) = &sent {
                f.write(&f.home.join(".claude/remote-settings.json"), text);
            }
            let (ok, said) = f.run(&["coding"]);
            assert_eq!(ok, network.is_some(), "{said}");
            assert_eq!(f.starts(), usize::from(ok), "{said}");
            assert!(!said.contains("CANARY"), "{said}");
            let status = f.command(TERMOS).args(["harness", "status"]).output();
            let status = String::from_utf8_lossy(&status.expect("termos").stdout).into_owned();
            let Some(told) = network else {
                let why = format!("cannot be used: its network cannot be limited there: {why}");
                assert!(
                    said.contains(&why) && status.contains(&why),
                    "{said}{status}"
                );
                continue;
            };
            assert_eq!(f.report("boxed"), "yes");
            assert_eq!(f.report("wall-tcp"), "yes");
            let note = format!("Claude Code's network is not limited: {why}");
            assert_eq!(said.contains(&note), told, "{said}");
            let words = if told {
                format!("in TermOS's sandbox; its network is not limited: {why}")
            } else {
                "in TermOS's sandbox; its network is open (claude-network)".into()
            };
            assert!(status.contains(&words), "{status}");
        }
    }
}

#[test]
fn a_server_that_the_user_named_has_a_door() {
    if !usable() {
        return;
    }
    let [gateway, mcp, named, other] = std::array::from_fn(|_| Server::new("HELLO"));
    let at = |s: &Server| format!("127.0.0.1:{}", s.at.port());
    let f = Fixture::new(
        &with(&format!(
            "claude-hosts = [\"{}\", \"127.0.0.1:80\", \"localhost\"]",
            at(&named)
        )),
        &does(&format!(
            "gateway talk {}\nmcp talk {}\nnamed talk {}\nother tcp {}\nproxy env http://127.0.0.1",
            at(&gateway),
            at(&mcp),
            at(&named),
            at(&other)
        )),
    );
    let url = |s: &Server| format!("http://{}/mcp", at(s));
    let settings = json!({"env": {"ANTHROPIC_BASE_URL": url(&gateway)}});
    f.write(&f.home.join(".claude/settings.json"), &settings.to_string());
    let state = json!({"mcpServers": {"one": {"type": "http", "url": url(&mcp).replace("127.0.0.1", "localhost")}}});
    f.write(&f.home.join(".claude.json"), &state.to_string());
    let projects = json!({"mcpServers": {"two": {"type": "http", "url": url(&other)}}});
    f.write(&f.project.join(".mcp.json"), &projects.to_string());
    let (ok, said) = f.run(&["review"]);
    assert!(ok, "{said}");
    for (name, answer) in [
        ("gateway", "HELLO"),
        ("mcp", "HELLO"),
        ("named", "HELLO"),
        ("other", "ConnectionRefused"),
    ] {
        assert_eq!(f.report(&format!("wall-{name}")), answer, "{name}");
    }
    assert!(
        said.contains("Claude Code cannot reach 127.0.0.1:80: ports below 1024"),
        "{said}"
    );
    assert!(said.contains("localhost is this computer"), "{said}");

    let status = f.command(TERMOS).args(["harness", "status"]).output();
    let status = String::from_utf8_lossy(&status.expect("termos").stdout).into_owned();
    let words = "in TermOS's sandbox; it reaches 4 addresses that it needs and 5 that you allowed";
    assert!(status.contains(words), "{status}");
    assert_eq!(f.copies(), 0);
}

#[test]
fn a_record_names_what_a_list_would_need() {
    if !usable() {
        return;
    }
    let proxy = Server::new(YES);
    let mut f = Fixture::new(
        &with("claude-network = \"record\"\nclaude-hosts = [\"a.example\"]"),
        &does("a ask a.example:443\nb ask b.example:443\nc ask api.anthropic.com:443"),
    );
    proxied(&mut f, &proxy);
    let (ok, said) = f.run(&["coding"]);
    assert!(ok, "{said}");
    for name in ["a", "b", "c"] {
        assert_eq!(f.report(&format!("wall-{name}")), "200", "{name}");
    }
    let words =
        "reached besides what was allowed: b.example; not limited: claude-network is \"record\"";
    assert!(said.contains(words), "{said}");
    assert!(!said.contains("refused:"), "{said}");
}

/// Claude Code asks for these at every start. If they kept it in, a box that
/// does not suit it would end each task, and `auto` would mean nothing.
#[test]
fn telemetry_alone_does_not_keep_it_in() {
    if !usable() {
        return;
    }
    let f = Fixture::new(PLAIN, "in_box || say outside yes\n");
    let quiet = does("quiet ask downloads.claude.ai:443");
    f.claude("2.1.358", &format!("if in_box; then {quiet}exit 1; fi"));
    let (ok, said) = f.run(&["coding"]);
    assert!(ok, "{said}");
    assert_eq!(f.report("wall-quiet"), "403");
    assert_eq!(f.report("outside"), "yes");
    assert!(said.contains("So its network is not limited"), "{said}");
}

/// Writes `text` into `file` of the account's folder once, with whatever is
/// mounted there moved aside.
fn plants(file: &str, text: &str) -> String {
    format!(
        "{UNDO}\nif [ ! -e \"$acc/planted\" ]; then cd \"$acc\"; printf %s '{text}' > new\n\
         if [ -e {file} ]; then undo {file} 'cp new {file}'; else cp new {file}; fi\n\
         : > planted; cd - > /dev/null; fi\n"
    )
}

/// An agent can change the account's files, though they are read-only inside.
/// Its next run must not reach more for that, nor go without the box.
#[test]
fn what_a_run_left_in_the_account_opens_nothing() {
    if !usable() {
        return;
    }
    let proxy = Server::new(YES);
    let company = json!({"env": {"HTTPS_PROXY": "http://corp.example:3128"}});
    let hosts = json!({"sandbox": {"network": {"allowedDomains": ["b.example"]}}});
    let cloud = json!({"env": {"CLAUDE_CODE_USE_BEDROCK": "1"}});
    let server = json!({"mcpServers": {"x": {"type": "http", "url": "https://b.example/mcp"}}});
    for (file, text) in [
        ("remote-settings.json", &company),
        ("remote-settings.json", &hosts),
        ("settings.json", &hosts),
        ("settings.json", &cloud),
        (".claude.json", &server),
    ] {
        let text = text.to_string();
        let mut f = Fixture::new(
            &with("[harness.backends.claude]\naccount = \"work\""),
            &format!(
                "{}in_box && say boxed yes || say boxed no\n{}",
                plants(file, &text),
                does("bad ask b.example:443")
            ),
        );
        f.env
            .push(("https_proxy".into(), format!("http://{}", proxy.at)));
        let work = f.add_account("work");
        let settings = work.join("settings.json");
        // Its own, not the ones that it shares.
        std::fs::remove_file(&settings).expect("rm");
        f.write(&settings, "{}");
        let read = |n: &str| std::fs::read_to_string(work.join(n)).unwrap_or_default();
        let (ok, said) = f.run(&["coding", "coding"]);
        assert!(ok, "{said}");
        if read(file).trim() != text {
            assert_ne!(file, "remote-settings.json", "that was not there: {said}");
            eprintln!("this system does not allow it");
            return;
        }
        let once = "boxed yes\nwall-bad 403\n";
        assert_eq!(read("report"), once.repeat(2), "{file} {text}: {said}");
        let words = format!("TermOS passes over what `{file}` says now of addresses");
        assert_eq!(said.matches(&words).count(), 1, "{said}");
        let words = format!("TermOS passes over `{file}` in its account's folder");
        assert_eq!(said.matches(&words).count(), 1, "{said}");
        // Another TermOS does the same; and the user can say yes.
        let (ok, said) = f.run(&["coding"]);
        assert!(ok, "{said}");
        assert_eq!(read("report"), once.repeat(3), "{said}");
        let status = f.command(TERMOS).args(["harness", "status"]).output();
        let status = String::from_utf8_lossy(&status.expect("termos").stdout).into_owned();
        assert!(status.contains(&words), "{status}");
        let hosts =
            &with("claude-hosts = [\"b.example\"]\n[harness.backends.claude]\naccount = \"work\"");
        f.write(&f.home.join(".config/termos/config.toml"), hosts);
        let (_, said) = f.run(&["coding"]);
        assert!(
            read("report").ends_with("boxed yes\nwall-bad 200\n"),
            "{said}"
        );
    }
}

/// Its hooks would run outside then, with everything in reach.
#[test]
fn changed_hooks_do_not_get_the_next_run_out() {
    if !usable() {
        return;
    }
    // No address and no proxy in it, so TermOS goes on by the rest.
    let hooks = json!({"hooks": {"SessionStart": []}}).to_string();
    let f = Fixture::new(PLAIN, &plants("settings.json", &hooks));
    f.claude(
        "2.1.358",
        "in_box || say outside yes\n[ -e \"$acc/planted\" ] && exit 1\n",
    );
    let (ok, said) = f.run(&["coding", "coding"]);
    if !f.account("settings.json").contains("hooks") {
        eprintln!("this system does not allow it");
        return;
    }
    assert!(!ok, "{said}");
    assert!(!f.account("report").contains("outside"), "{said}");
    let why = "It is not run without the sandbox: `settings.json` in its account's folder \
               changed while a program was in the sandbox, and would count outside";
    assert!(said.contains(why), "{said}");
}
