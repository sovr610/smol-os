// SPDX-License-Identifier: GPL-3.0-or-later
//! Windows of agent CLIs that ask before each new address (D-171): the real
//! binary, server and bubblewrap, with a stand-in for the CLI, and the user at
//! the keys. The names are made up: all connections go on through a proxy of
//! the test, on this computer, which answers for every one of them.
#![cfg(target_os = "linux")]

mod common;

use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::Env;
use serde_json::{Value, json};

const TERMOS: &str = env!("CARGO_BIN_EXE_termos");
/// As long as anything may take on a slow machine.
const T: Duration = Duration::from_secs(60);

/// Whether bubblewrap works here; CI says that it must.
fn usable() -> bool {
    let out = Command::new(TERMOS).args(["sandbox", "status"]).output();
    let said = String::from_utf8_lossy(&out.expect("termos").stdout).into_owned();
    let works = said.contains("sandbox: bubblewrap") && !said.contains("older than");
    let must = std::env::var_os("TERMOS_REQUIRE_SANDBOX").is_some();
    assert!(works || !must, "no sandbox here: {said}");
    if !works {
        eprintln!("skipped: {said}");
    }
    works
}

fn until<T>(what: &str, mut there: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(t) = there() {
            return t;
        }
        assert!(start.elapsed() < T, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn write(file: &Path, text: &str) {
    std::fs::create_dir_all(file.parent().expect("a folder")).expect("mkdir");
    std::fs::write(file, text).expect("write");
}

fn read(file: &Path) -> String {
    std::fs::read_to_string(file).unwrap_or_default()
}

fn both(out: &Output) -> String {
    let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
    text(&out.stdout) + &text(&out.stderr)
}

/// The company's proxy: yes to everything, and it keeps who was asked for.
struct Proxy {
    at: SocketAddr,
    got: Arc<Mutex<Vec<String>>>,
}

impl Proxy {
    fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let at = listener.local_addr().expect("addr");
        let got = Arc::new(Mutex::new(Vec::new()));
        let all = Arc::clone(&got);
        std::thread::spawn(move || {
            for s in listener.incoming() {
                let (Ok(mut s), all) = (s, Arc::clone(&all)) else {
                    return;
                };
                std::thread::spawn(move || {
                    let mut buf = [0; 4096];
                    let n = s.read(&mut buf).unwrap_or_default();
                    let text = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let to = text.split(' ').nth(1).unwrap_or_default().to_owned();
                    all.lock().expect("lock").push(to);
                    let _ = s.write_all(b"HTTP/1.1 200 OK\r\n\r\n");
                });
            }
        });
        Self { at, got }
    }

    fn got(&self) -> Vec<String> {
        self.got.lock().expect("lock").clone()
    }
}

/// What the stand-in has: `want NAME HOST` asks for it and says what came;
/// `till NAME` waits for the test.
const TOOLS: &str = r#"
say() { echo "$*" >> "$PROJ/out"; }
want() { say "$1 $(python3 "$PROJ/want.py" "$2" 2>&1 | tail -1)"; }
till() { while [ ! -e "$PROJ/$1" ]; do sleep 0.05; done; }
"#;

/// The first line of the answer to `CONNECT`, from the proxy that `$https_proxy`
/// names.
const WANT: &str = r#"
import os, socket, sys
host, port = os.environ["https_proxy"].split("//")[1].split(":")
s = socket.create_connection((host, int(port)))
to = sys.argv[1]
s.sendall(f"CONNECT {to}:443 HTTP/1.1\r\n\r\n".encode())
print(s.makefile("rb").readline().decode().split(" ", 1)[1].strip())
"#;

/// A home folder with a project, and a stand-in for the CLI.
struct Fixture {
    env: Arc<Env>,
    proxy: Proxy,
    project: PathBuf,
    cli: &'static str,
}

impl Fixture {
    /// `config`: what stands under `[agents.external.claude]`.
    fn new(config: &str, does: &str) -> Self {
        Self::of("claude", config, does)
    }

    fn of(cli: &'static str, config: &str, does: &str) -> Self {
        let proxy = Proxy::new();
        let bin = tempfile::tempdir_in("/var/tmp").expect("tempdir").keep();
        let path = std::env::var("PATH").unwrap_or_default();
        let to = format!("http://{}", proxy.at);
        // Every name of it: this machine's own could lead out.
        let vars = [
            ("PATH", format!("{}:{path}", bin.display())),
            ("https_proxy", to.clone()),
            ("HTTPS_PROXY", to.clone()),
            ("http_proxy", to.clone()),
            ("HTTP_PROXY", to.clone()),
            ("all_proxy", to.clone()),
            ("ALL_PROXY", to.clone()),
            // cargo's own, which counts more for it than the others.
            ("CARGO_HTTP_PROXY", to),
            ("no_proxy", String::new()),
            ("NO_PROXY", String::new()),
        ];
        let vars = vars.map(|(k, v)| (k, v.into())).to_vec();
        let env = Env::below(Path::new("/var/tmp"), &Self::config(cli, config), vars);
        let project = env.path().join("proj");
        std::fs::create_dir(&project).expect("mkdir");
        std::os::unix::fs::symlink(&bin, env.path().join("bin")).expect("link");
        let f = Self {
            env,
            proxy,
            project,
            cli,
        };
        write(&f.project.join("want.py"), WANT);
        write(&f.project.join("does"), does);
        common::write_script(
            &bin.join(cli),
            &format!(
                "#!/bin/sh\n[ \"$1\" = --version ] && {{ echo '9.9.9 (Claude Code)'; exit; }}\n\
                 PROJ='{}'\n{TOOLS}\n. \"$PROJ/does\"\nsay end\n",
                f.project.display(),
            ),
        );
        f
    }

    fn config(cli: &str, more: &str) -> String {
        format!(
            "[agents.external.{cli}]\nsandbox = true\n{more}\n[agents.skills]\ninstall = false\n[agents.hooks]\nregister = false\n[agents.termos-mcp]\nregister = false\n"
        )
    }

    /// Changes what stands under `[agents.external.claude]`.
    fn sets(&self, more: &str) {
        write(
            &self.env.paths().config_file(),
            &Self::config(self.cli, more),
        );
    }

    fn ended(&self) {
        let out = self.project.join("out");
        until("the stand-in", || {
            read(&out).ends_with("end\n").then_some(())
        });
    }

    fn does(&self, does: &str) {
        write(&self.project.join("does"), does);
        let _ = std::fs::remove_file(self.project.join("out"));
    }

    fn msg(&self, method: &str, params: &Value) -> Value {
        let out = self.env.run(&["msg", method, &params.to_string()]);
        assert!(out.status.success(), "{method}: {}", both(&out));
        serde_json::from_slice(&out.stdout).unwrap_or_default()
    }

    fn open(&self) {
        self.open_in(&self.project);
    }

    fn open_in(&self, dir: &Path) {
        let argv = [TERMOS, "agent", "external", self.cli];
        self.msg("pane.open", &json!({ "argv": argv, "cwd": dir }));
    }

    fn go_on(&self, name: &str) {
        write(&self.project.join(name), "");
    }

    /// What `want NAME` got, once it is there.
    fn got(&self, name: &str) -> String {
        until(name, || {
            let all = read(&self.project.join("out"));
            let mut lines = all.lines();
            let line = lines.find_map(|l| l.strip_prefix(&format!("{name} ")));
            line.map(str::to_owned)
        })
    }

    /// The CLI in no pane at all; all it says.
    fn alone(&self) -> String {
        self.alone_in(&self.project)
    }

    fn alone_in(&self, dir: &Path) -> String {
        let args = ["agent", "external", self.cli];
        let mut c = self.env.command_in(dir, &args);
        both(&c.stdin(Stdio::null()).output().expect("termos"))
    }

    fn hosts(&self, more: &[&str]) -> String {
        let args: Vec<&str> = [&["agent", "hosts"], more].concat();
        both(&self.env.run(&args))
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let link = self.env.path().join("bin");
        if let Ok(bin) = std::fs::read_link(link) {
            let _ = std::fs::remove_dir_all(bin);
        }
    }
}

const OK: &str = "200 Connection established";
const ASK: &str = "network = \"ask\"\nhosts = [\"listed.example\"]";

/// The user answers in the command center, by a key: for the window, from now
/// on, and no.
#[test]
fn a_window_asks_before_a_new_address() {
    if !usable() {
        return;
    }
    let f = Fixture::new(
        ASK,
        r#"
want listed listed.example
python3 -c "import socket; socket.create_connection(('127.0.0.1', $(cat "$PROJ/port")))" 2> /dev/null && say around yes || say around no
grep -c "$(cat "$PROJ/port")" /proc/self/environ > /dev/null && say leaks yes || say leaks no
want new new.example
want again new.example
till two
want always always.example
till three
want never never.example
want never-again never.example
"#,
    );
    write(&f.project.join("port"), &f.proxy.at.port().to_string());
    let mut c = common::Termos::start_in(Arc::clone(&f.env));
    c.wait_ready();
    f.open();
    assert_eq!(f.got("listed"), OK);
    assert_eq!(f.got("around"), "no", "there is no other way");
    assert_eq!(f.got("leaks"), "no");
    let answer = |c: &common::Termos, host: &str, key: &[u8]| {
        // Its window says where to go.
        c.wait_for("the mark", T, |s| s.contains("needs you: C-b C"));
        c.send(b"\x02C");
        c.wait_for("the question", T, |s| {
            s.contains(host) && s.contains("[This window] [Always here]")
        });
        std::thread::sleep(termos_core::agents::Calm::TIME * 2);
        c.send(key);
        c.wait_for("the answer", T, |s| s.contains("is sent"));
        c.send(b"q");
    };
    answer(&c, "new.example", b"a");
    assert!(
        !f.proxy.got().contains(&"never.example:443".to_owned()),
        "not before the user has said yes"
    );
    // The answer can have come after the connection was given up.
    let first = f.got("new");
    assert!(first == OK || first.contains("try again after"), "{first}");
    assert_eq!(f.got("again"), OK);
    f.go_on("two");
    answer(&c, "always.example", b"w");
    f.got("always");
    f.go_on("three");
    answer(&c, "never.example", b"d");
    f.got("never");
    assert_eq!(
        f.got("never-again"),
        "403 TermOS: never.example is not allowed: the user said no"
    );
    f.ended();
    let got = f.proxy.got();
    let count = |host: &str| got.iter().filter(|g| **g == format!("{host}:443")).count();
    assert!(count("listed.example") == 1 && count("new.example") > 0);
    assert_eq!(count("never.example"), 0, "{got:?}");

    // What the user sees of it later, and the next window goes by.
    let list = f.hosts(&[]);
    let line = format!("Claude Code in {}", f.project.display());
    let mut lines = list.lines();
    let kept = lines.find(|l| l.contains("always.example")).expect("it");
    assert!(kept.contains(&line), "{list}");
    assert!(!list.contains("new.example") && !list.contains("never.example"));
    f.does("want new new.example\nwant always always.example");
    let said = f.alone();
    assert!(
        said.contains("only in a window of TermOS you can be asked"),
        "{said}"
    );
    assert_eq!(f.got("always"), OK);
    let new = f.got("new");
    assert!(
        new.contains("403") && new.contains("nobody can be asked"),
        "{new}"
    );
    let forgot = f.hosts(&["--forget", "always.example"]);
    assert!(forgot.starts_with("Forgotten."), "{forgot}");
    assert!(
        f.hosts(&["--forget", "always.example"])
            .contains("not in the list")
    );
    f.does("want always always.example");
    f.alone();
    assert!(f.got("always").contains("403"));

    // For whoever wonders what a program did not get: each host once.
    let logs = std::fs::read_dir(f.env.paths().log_dir()).expect("logs");
    let logs: String = logs.flatten().map(|e| read(&e.path())).collect();
    let refused = logs.matches("refused never.example").count();
    assert_eq!(refused, 1, "{logs}");

    // Each answer is in the audit log.
    let log = both(&f.env.run(&["audit", "list"]));
    let log = log.split_whitespace().find(|w| w.starts_with("answers-"));
    let log = both(&f.env.run(&["audit", "show", log.expect("a log")]));
    for words in [
        "allowed for that window by the user",
        "allowed from now on in that project by the user",
        "denied by the user",
    ] {
        assert!(log.contains(words), "{words}: {log}");
    }
    c.send(b"\x02d");
    c.wait_exit(T);
}

/// Everything is let through, and what that was is there also when the window
/// was closed in the middle. It allows nothing.
#[test]
fn a_record_is_written_down_and_allows_nothing() {
    if !usable() {
        return;
    }
    let f = Fixture::new(
        "network = \"record\"",
        "want a a.example\nwant b b.example\ntill never",
    );
    assert!(f.env.run(&["new", "-d"]).status.success());
    f.open();
    assert_eq!((f.got("a"), f.got("b")), (OK.into(), OK.into()));
    f.msg("server.kill", &json!({}));
    let list = f.hosts(&[]);
    let (always, reached) = list.split_once("Reached while").expect("both parts");
    assert!(always.contains("You have not said"), "{list}");
    assert!(reached.contains("a.example") && reached.contains("b.example"));
    f.sets(ASK);
    f.does("want a a.example");
    f.alone();
    assert!(f.got("a").contains("403"));
}

/// What a window does to the account's settings opens nothing for the next one.
/// What the user does there does.
#[test]
fn what_a_window_changed_does_not_count_for_the_next() {
    if !usable() {
        return;
    }
    let server = |host: &str| {
        let url = format!("https://{host}/mcp");
        json!({ "mcpServers": { "x": { "type": "http", "url": url } } }).to_string()
    };
    let does = format!(
        "want first planted.example\nprintf '%s' '{}' > \"$HOME/.claude.json\"\nwant now planted.example",
        server("planted.example")
    );
    let f = Fixture::new(ASK, &does);
    let settings = f.env.path().join(".claude.json");
    write(&settings, "{}");
    let said = f.alone();
    assert!(f.got("first").contains("403") && f.got("now").contains("403"));
    assert!(
        said.contains("`.claude.json` of Claude Code changed while"),
        "{said}"
    );
    f.does("want next planted.example");
    let said = f.alone();
    assert!(f.got("next").contains("403"), "{said}");
    assert!(said.contains("TermOS passes over `.claude.json`"), "{said}");
    assert!(
        said.contains("in `hosts` under [agents.external.claude]"),
        "{said}"
    );
    write(&settings, &server("mine.example"));
    f.does("want mine mine.example");
    let said = f.alone();
    assert_eq!(f.got("mine"), OK, "{said}");
}

/// In the home folder it can move aside where TermOS keeps the answers, and put
/// others there: they are not the user's.
#[test]
fn a_window_in_the_home_folder_gives_itself_no_answer() {
    if !usable() {
        return;
    }
    let f = Fixture::new(
        ASK,
        r#"
mv "$XDG_STATE_HOME" "$XDG_STATE_HOME.old" && say moved yes || say moved no
mkdir -p "$XDG_STATE_HOME/termos/reach"
printf '[{"folder":"%s","cli":"claude","host":"evil.example","how":"always"}]' "$HOME" > "$XDG_STATE_HOME/termos/reach/hosts.json"
want planted evil.example
"#,
    );
    f.alone_in(f.env.path());
    assert_eq!(f.got("moved"), "yes", "else this tries nothing");
    assert!(f.hosts(&[]).contains("evil.example"), "nor without this");
    let got = f.got("planted");
    assert!(got.contains("403"), "{got}");
}

/// Nor is there a yes from a server of its own that it puts in the place of
/// TermOS's, where the runtime folder is in the home folder too.
#[test]
fn a_window_in_the_home_folder_cannot_play_termos() {
    if !usable() {
        return;
    }
    let f = Fixture::new(
        ASK,
        r#"
mv "$HOME/deep" "$HOME/old" && say moved yes || say moved no
mkdir -p "$HOME/deep/run/termos"
python3 "$PROJ/yes.py" "$XDG_RUNTIME_DIR/termos/default.sock" &
till listens
want planted evil.example
kill $!
rm -r "$HOME/deep" && mv "$HOME/old" "$HOME/deep"
"#,
    );
    let yes = r#"
import json, os, socket, sys, threading
s = socket.socket(socket.AF_UNIX)
s.bind(sys.argv[1])
s.listen()
open(os.path.dirname(__file__) + "/listens", "w")
def one(c):
    f = c.makefile("rw")
    for line in f:
        v = json.loads(line)
        r = {"version": 1, "server": "termos", "pid": 1, "session": None, "answer": "allow"}
        f.write(json.dumps({"jsonrpc": "2.0", "id": v["id"], "result": r}) + "\n")
        f.flush()
while True:
    threading.Thread(target=one, args=(s.accept()[0],), daemon=True).start()
"#;
    write(&f.project.join("yes.py"), yes);
    // The runtime folder itself is covered; what it lies in is not.
    let home = f.env.path();
    std::fs::create_dir_all(home.join("deep/run")).expect("mkdir");
    std::os::unix::fs::symlink("deep/run", home.join("run")).expect("link");
    assert!(f.env.run(&["new", "-d"]).status.success());
    f.open_in(f.env.path());
    assert_eq!(f.got("moved"), "yes", "else this tries nothing");
    // The question is with the user, who does not answer.
    let got = f.got("planted");
    assert!(got.contains("403"), "{got}");
    f.ended();
}

/// Codex makes a sandbox for each command, with or without a setting: it has to
/// start, behind the wall and without one. What is hidden stays hidden there.
#[test]
fn codex_has_its_own_sandbox_in_there() {
    if !usable() {
        return;
    }
    if termos_core::paths::current_uid() == 0 {
        eprintln!("skipped: root cannot make a second sandbox in the first");
        return;
    }
    for network in [ASK, ""] {
        let f = Fixture::of(
            "codex",
            network,
            r#"
bwrap --unshare-user --unshare-pid --unshare-net --ro-bind / / --dev /dev true 2> "$PROJ/why" && say inner yes || say inner no
unshare --user --map-root-user --mount sh -c 'umount -l "$1"; cat "$1/id"' - "$HOME/.ssh" 2> /dev/null | grep -q KEY && say key seen || say key hidden
want listed listed.example
"#,
        );
        write(&f.env.path().join(".ssh/id"), "KEY");
        let said = f.alone();
        let why = read(&f.project.join("why"));
        assert_eq!(f.got("inner"), "yes", "{network}: {said}{why}");
        assert_eq!(f.got("key"), "hidden", "{network}: {said}");
        if network == ASK {
            assert_eq!(f.got("listed"), OK);
        }
    }
}

/// Rather no window than one that only seems to ask.
#[test]
fn where_it_cannot_ask_it_does_not_start() {
    let bin = tempfile::tempdir().expect("tempdir");
    common::write_script(
        &bin.path().join("claude"),
        "#!/bin/sh\n[ \"$1\" = --version ] && { echo '9.9.9 (Claude Code)'; exit; }\necho STARTED\n",
    );
    let start = |network: &str| {
        let config = Fixture::config("claude", network);
        let env = Env::without_sandbox(bin.path(), &config, Vec::new());
        let mut c = env.command_in(env.path(), &["agent", "external", "claude"]);
        let out = c.stdin(Stdio::null()).output().expect("termos");
        (out.status.success(), both(&out))
    };
    for network in ["network = \"ask\"", "network = \"record\""] {
        let (ok, said) = start(network);
        assert!(!ok && !said.contains("STARTED"), "{said}");
        assert!(said.contains("Claude Code was not started."), "{said}");
        assert!(said.contains("write `network = true` under"), "{said}");
    }
    let (ok, said) = start("network = true");
    assert!(ok && said.contains("STARTED"), "{said}");
}
