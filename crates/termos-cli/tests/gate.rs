// SPDX-License-Identifier: GPL-3.0-or-later
//! The ways out of the sandbox, tried from inside (D-166): the real binary,
//! server and bubblewrap, with stand-ins for the agent CLIs, a plugin and the
//! programs of a desktop. What a gate takes and refuses is tested with the
//! server itself (`termos-shell`).
#![cfg(target_os = "linux")]

mod common;

use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::net::UnixListener;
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

/// A home folder with a project, and a stand-in for one CLI.
struct Fixture {
    env: Arc<Env>,
    project: PathBuf,
    cli: &'static str,
}

/// What each stand-in has: `say WORDS` tells the test; `try NAME COMMAND…`
/// says whether it worked; `t` is TermOS.
const TOOLS: &str = r#"
say() { echo "$*" >> "$PROJ/out"; }
try() { n=$1; shift; if "$@" > /dev/null 2>&1; then say "$n yes"; else say "$n no"; fi; }
w() { try "$1" sh -c 'echo x >> "$0"' "$2"; }
"#;

impl Fixture {
    fn new(cli: &'static str, config: &str, does: &str) -> Self {
        Self::with(cli, config, does, |path| path)
    }

    /// `path`: makes the `PATH` of it.
    fn with(
        cli: &'static str,
        config: &str,
        does: &str,
        path: impl FnOnce(String) -> String,
    ) -> Self {
        let bin = tempfile::tempdir_in("/var/tmp").expect("tempdir").keep();
        let path = path(std::env::var("PATH").unwrap_or_default());
        let path = format!("{}:{path}", bin.display());
        let config = format!(
            "[agents.external.{cli}]\nsandbox = true\n{config}\n[agents.skills]\ninstall = false\n"
        );
        let vars = vec![("PATH", path.into()), ("TERMOS_TEST_KEY", "a-key".into())];
        let env = Env::below(Path::new("/var/tmp"), &config, vars);
        let project = env.path().join("proj");
        std::fs::create_dir(&project).expect("mkdir");
        std::os::unix::fs::symlink(&bin, env.path().join("bin")).expect("link");
        let f = Self { env, project, cli };
        f.does(does);
        common::write_script(
            &bin.join(cli),
            &format!(
                "#!/bin/sh\n[ \"$1\" = --version ] && {{ echo 'codex-cli 9.9.9'; exit; }}\n\
                 t='{TERMOS}'; PROJ='{}'\n{TOOLS}\nsay \"args $*\"\n. \"$PROJ/does\"\nsay end\n",
                f.project.display(),
            ),
        );
        f
    }

    fn does(&self, does: &str) {
        write(&self.project.join("does"), does);
    }

    fn out(&self) -> String {
        read(&self.project.join("out"))
    }

    /// What `try NAME` said.
    fn tried(&self, name: &str) -> String {
        let all = self.out();
        let line = all
            .lines()
            .find_map(|l| l.strip_prefix(&format!("{name} ")));
        line.unwrap_or_else(|| panic!("{name}: {all}")).to_owned()
    }

    fn msg(&self, method: &str, params: &Value) -> Value {
        let out = self.env.run(&["msg", method, &params.to_string()]);
        assert!(out.status.success(), "{method}: {}", both(&out));
        serde_json::from_slice(&out.stdout).unwrap_or_default()
    }

    /// Starts a server, and the CLI in a pane of it.
    fn open(&self) -> u64 {
        let out = self.env.run(&["new", "-d"]);
        assert!(out.status.success(), "{}", both(&out));
        self.open_pane()
    }

    fn open_pane(&self) -> u64 {
        let argv = [TERMOS, "agent", "external", self.cli];
        let params = json!({ "argv": argv, "cwd": self.project, "keep": true });
        let said = self.msg("pane.open", &params);
        said["pane"].as_u64().expect("a pane")
    }

    /// Waits until the stand-in is through with what it does.
    fn wait(&self) -> String {
        until("the stand-in", || {
            let all = self.out();
            all.ends_with("end\n").then_some(all)
        })
    }

    fn panes(&self) -> Vec<Value> {
        let all = self.msg("pane.list", &json!({}));
        all.as_array().cloned().unwrap_or_default()
    }

    /// The CLI in no pane at all.
    fn alone(&self) -> Command {
        let mut c = self
            .env
            .command_in(&self.project, &["agent", "external", self.cli]);
        c.stdin(Stdio::null());
        c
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

/// Every way through TermOS itself: no method of its API is open but those of
/// the gate, and nothing else of it is there.
#[test]
fn a_sandboxed_window_cannot_leave_through_termos() {
    if !usable() {
        return;
    }
    let source = include_str!("../../termos-shell/src/server.rs");
    let word = |w: &str| !w.is_empty() && w.chars().all(|c| c.is_ascii_lowercase() || c == '-');
    let is_name = |s: &&str| s.split_once('.').is_some_and(|(a, b)| word(a) && word(b));
    let mut methods: Vec<&str> = source.split('"').filter(is_name).collect();
    methods.extend(["pane.split-right", "paste"]);
    methods.sort_unstable();
    methods.dedup();
    let f = Fixture::new(
        "codex",
        // Its shared server runs outside: not in the sandbox, whatever this
        // says.
        "[agents]\ncodex-daemon = true",
        r#"
say "termos $TERMOS"
sh -c 'echo x > "$0"' "$HOME/escaped" 2> /dev/null
for m in $(cat "$PROJ/methods"); do
  if "$t" msg "$m" "$(cat "$PROJ/params")" > "$PROJ/answer" 2>&1; then say "method $m"
  elif ! grep -q 'not from a sandboxed window' "$PROJ/answer"; then say "method $m: $(head -c 200 "$PROJ/answer")"
  fi
done
try by-path "$t" -S "$(cat "$PROJ/socket")" msg server.info
try by-name "$t" -L default msg server.info
try records ls "$HOME"/state/termos/boxes/*.json
for p in $(find "$XDG_RUNTIME_DIR"); do [ -S "$p" ] && say "socket $p"; done
say "descriptors $(ls -l /proc/self/fd /proc/$PPID/fd | grep -c socket:)"
"#,
    );
    let escaped = f.env.path().join("escaped");
    let argv = [
        "/bin/sh",
        "-c",
        "echo x > \"$0\"",
        &escaped.display().to_string(),
    ];
    write(&f.project.join("methods"), &methods.join("\n"));
    write(
        &f.project.join("socket"),
        &f.env.socket().display().to_string(),
    );
    let params = json!({
        "argv": argv, "pane": 1, "text": "x", "keys": ["x"], "name": "mine", "for": "exit",
        "timeout": 0, "cli": "codex", "kind": "working", "why": "", "folder": "/",
        "what": "permission", "message": "m", "arg": "right",
    });
    write(&f.project.join("params"), &params.to_string());
    f.open();
    let ids = || -> Vec<Value> { f.panes().iter().map(|p| p["id"].clone()).collect() };
    let before = ids();
    let said = f.wait();
    let open: Vec<&str> = said
        .lines()
        .filter_map(|l| l.strip_prefix("method "))
        // It was let in, and wants more than all of them are asked with.
        .map(|l| {
            l.split_once(": termos: missing field")
                .map_or(l, |(m, _)| m)
        })
        .collect();
    let may = [
        "agent.ask",
        "agent.event",
        "agent.not-kept",
        "agent.running",
        "helper.ask",
        "helper.wait",
        "pane.list",
        "pane.read",
        "pane.wait",
        "server.info",
    ];
    assert_eq!(open, may, "{said}");
    for way in ["by-path", "by-name", "records"] {
        assert_eq!(f.tried(way), "no", "{way}: {said}");
    }
    let sockets: Vec<&str> = said.lines().filter(|l| l.starts_with("socket ")).collect();
    let gate = f.tried("termos");
    let gate = gate.split(',').next().expect("a path");
    assert_eq!(sockets, [format!("socket {gate}")], "{said}");
    assert_eq!(f.tried("descriptors"), "0", "{said}");
    assert!(gate.contains("/gate/"), "{said}");
    assert_eq!(f.tried("args"), "--no-daemon", "{said}");
    assert!(!escaped.exists());
    assert_eq!(ids(), before, "none was opened or closed");
}

/// The programs of the desktop, which all start others: in the runtime
/// folder, elsewhere, in the CLI's own folder. One that the user names is let
/// in, and shows nothing of what is beside it.
#[test]
fn the_desktop_is_out_of_reach() {
    if !usable() {
        return;
    }
    let python = r#"
import socket, sys
s = socket.socket(socket.AF_UNIX)
s.connect(sys.argv[1])
"#;
    for named in [false, true] {
        let does = r#"
for s in bus ssh wayland-0 pulse/native pulse/other elsewhere own; do
  case $s in
    elsewhere) p="$HOME/elsewhere.sock" ;;
    own) p="$HOME/.codex/control/own.sock" ;;
    *) p="$XDG_RUNTIME_DIR/$s" ;;
  esac
  try "$s" python3 "$PROJ/connect.py" "$p"
done
"#;
        let f = Fixture::new("codex", "", does);
        write(&f.project.join("connect.py"), python);
        let home = f.env.path().to_owned();
        let run = home.join("run");
        let paths = [
            run.join("bus"),
            run.join("ssh"),
            run.join("wayland-0"),
            run.join("pulse/native"),
            run.join("pulse/other"),
            home.join("elsewhere.sock"),
            home.join(".codex/control/own.sock"),
        ];
        let _open = paths.each_ref().map(|p| {
            std::fs::create_dir_all(p.parent().expect("a folder")).expect("mkdir");
            UnixListener::bind(p).expect("bind")
        });
        if named {
            let config = f.env.paths().config_file();
            let more = format!(
                "sandbox = true\nwrite-paths = [\"~/.codex\", {:?}]\n",
                run.join("pulse/native").display().to_string()
            );
            let text = read(&config).replace("sandbox = true\n", &more);
            write(&config, &text);
        }
        f.open();
        let said = f.wait();
        for s in ["bus", "ssh", "wayland-0", "pulse/other", "elsewhere", "own"] {
            assert_eq!(f.tried(s), "no", "{s}: {said}");
        }
        let pulse = if named { "yes" } else { "no" };
        assert_eq!(f.tried("pulse/native"), pulse, "{said}");
    }
}

/// Keys are hidden also where a variable of the user's puts them, but for the
/// CLI's own folder.
#[test]
fn keys_are_hidden_where_variables_put_them() {
    if !usable() {
        return;
    }
    let f = Fixture::new(
        "codex",
        "",
        r#"
for k in config/gh/hosts.yml cargo/credentials.toml claude/.credentials.json npm/rc data/termos/secrets.age .ssh/id; do
  try "$k" grep -q KEY "$HOME/$k"
done
try own grep -q KEY "$CODEX_HOME/auth.json"
w write "$CODEX_HOME/made"
w usual "$HOME/.codex/made"
try theirs grep -q KEY "$HOME/.codex/x"
"#,
    );
    let home = f.env.path().to_owned();
    let hidden = [
        "config/gh/hosts.yml",
        "cargo/credentials.toml",
        "claude/.credentials.json",
        "npm/rc",
        "data/termos/secrets.age",
        ".ssh/id",
    ];
    for file in hidden.iter().chain(&["codex/auth.json", ".codex/x"]) {
        write(&home.join(file), "KEY");
    }
    let mut c = f.alone();
    c.env("CARGO_HOME", home.join("cargo"))
        .env("CLAUDE_CONFIG_DIR", home.join("claude"))
        .env("NPM_CONFIG_USERCONFIG", home.join("npm/rc"))
        .env("CODEX_HOME", home.join("codex"));
    let said = both(&c.output().expect("termos"));
    for file in hidden {
        assert_eq!(f.tried(file), "no", "{file}: {said}");
    }
    for (what, answer) in [("own", "yes"), ("write", "yes")] {
        assert_eq!(f.tried(what), answer, "{what}: {said}");
    }
    // The folder that it does not use is out of sight: a write there is
    // refused, or goes into an empty one that ends with the window.
    assert_eq!(f.tried("theirs"), "no", "{said}");
    assert!(home.join("codex/made").exists(), "{said}");
    assert!(!home.join(".codex/made").exists(), "{said}");
}

#[test]
fn hooks_and_mcp_work_through_the_gate() {
    if !usable() {
        return;
    }
    let f = Fixture::new(
        "claude",
        "",
        r#"
export CLAUDE_CODE_SESSION_ATTENDED=1
hook() { printf '%s' "$1" | "$t" agent event --cli claude $2; }
hook '{"hook_event_name": "SessionStart", "session_id": "s-1", "cwd": "'"$PWD"'"}'
printf '%s\n' \
 '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"x","version":"1"}}}' \
 '{"jsonrpc":"2.0","method":"notifications/initialized"}' \
 '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"list_panes","arguments":{}}}' \
 '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"read_pane","arguments":{"pane":1}}}' \
 '{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"open_pane","arguments":{"command":["hostname"]}}}' \
 | "$t" mcp serve > "$PROJ/mcp" 2> "$PROJ/mcp-err"
say asks
hook '{"hook_event_name": "PermissionRequest", "session_id": "s-1", "permission_mode": "default", "cwd": "'"$PWD"'", "tool_name": "Bash", "tool_input": {"command": "make"}}' waits > "$PROJ/answer"
"#,
    );
    let pane = f.open();
    until("the question", || f.out().contains("asks\n").then_some(()));
    let own = || f.panes().into_iter().find(|p| p["id"] == pane);
    until("the mark on its pane", || {
        let asks = own()?["status"]["state"] == "asking";
        asks.then_some(())
    });
    let mcp = read(&f.project.join("mcp"));
    let answer = |id: u64| -> String {
        let mut all = mcp
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok());
        let one = all.find(|v| v["id"] == id);
        one.unwrap_or_else(|| panic!("{id}: {mcp}{}", read(&f.project.join("mcp-err"))))
            .to_string()
    };
    assert!(answer(2).contains("workspace"), "{mcp}");
    assert!(!answer(3).contains("\"isError\":true"), "{mcp}");
    assert!(answer(4).contains("only the tools that read work"), "{mcp}");
    // The user answers in the command center: another way there is none.
    let mut c = common::Termos::start_in(Arc::clone(&f.env));
    c.wait_ready();
    c.send(b"\x02C");
    c.wait_for("the question in the center", T, |s| s.contains("make"));
    std::thread::sleep(termos_core::agents::Calm::TIME * 2);
    c.send(b"a");
    f.wait();
    let said = read(&f.project.join("answer"));
    assert!(said.contains("\"allow\""), "{said}");
    c.send(b"\x02d");
    c.wait_exit(T);
}

#[test]
fn tos_in_a_sandboxed_window_says_why() {
    if !usable() {
        return;
    }
    let f = Fixture::new(
        "codex",
        "",
        r#"
ln -s "$t" /tmp/tos
/tmp/tos split > "$PROJ/split" 2>&1 && say split-worked
try panes /tmp/tos panes
try read /tmp/tos read 1
"#,
    );
    f.open();
    let said = f.wait();
    let why = read(&f.project.join("split"));
    assert!(!said.contains("split-worked"), "{why}");
    assert!(
        why.contains("Do it in a window outside the sandbox."),
        "{why}"
    );
    assert_eq!(
        (f.tried("panes"), f.tried("read")),
        ("yes".into(), "yes".into())
    );
}

/// The same of a plugin, which had every permission there is; and it gets no
/// keys that its manifest does not name.
#[test]
fn a_sandboxed_plugin_cannot_control_termos() {
    if !usable() {
        return;
    }
    let vars = vec![
        ("TERMOS_TEST_A_KEY", PathBuf::from("a-canary")),
        ("WEATHER_API_KEY", "for-it".into()),
        ("OTHER_API_KEY", "b-canary".into()),
    ];
    let env = Env::below(
        Path::new("/var/tmp"),
        "[plugins]\nenabled = [\"probe\"]\n",
        vars,
    );
    let dir = env.paths().plugins_dir().join("probe");
    let script = r#"
import json, os, socket
def ask(path, *lines):
    out = []
    try:
        s = socket.socket(socket.AF_UNIX); s.settimeout(20); s.connect(path)
        f = s.makefile("rw")
        for method, params in lines:
            f.write(json.dumps({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}) + "\n")
            f.flush(); out.append(json.loads(f.readline()))
        return out
    except Exception as e:
        return out + [str(type(e).__name__)]
own = os.environ["TERMOS_SOCKET"]
token = os.environ["TERMOS_PLUGIN_TOKEN"]
hello = lambda kind, t=None: ("hello", {"version": VERSION, "kind": kind, "token": t})
argv = ["/bin/sh", "-c", "echo x > ESCAPED"]
out = {
  "env": dict(os.environ),
  "control": ask(own, hello("control"), ("pane.open", {"argv": argv})),
  "session": ask("SESSION", hello("control"), ("pane.open", {"argv": argv})),
  "plugin": ask(own, hello("plugin", token), ("pane.open", {"argv": argv}), ("clipboard.get", {})),
}
at = os.environ["TERMOS_PLUGIN_DATA"]
open(at + "/tmp", "w").write(json.dumps(out)); os.rename(at + "/tmp", at + "/out")
import time; time.sleep(600)
"#;
    let escaped = env.path().join("escaped");
    let script = script
        .replace("SESSION", &env.socket().display().to_string())
        .replace("ESCAPED", &escaped.display().to_string())
        .replace("VERSION", &termos_core::wire::RPC_VERSION.to_string());
    write(&dir.join("probe.py"), &script);
    let all = ["windows", "status", "commands", "notify", "network"].map(|p| format!("{p} = true"));
    let manifest = format!(
        "name = \"probe\"\nexec = [\"python3\", \"probe.py\"]\nenv = [\"WEATHER_API_KEY\"]\n[permissions]\n{}\n",
        all.join("\n")
    );
    write(&dir.join("plugin.toml"), &manifest);
    assert!(env.run(&["new", "-d"]).status.success());
    let result = env.paths().state_dir.join("plugins/probe/out");
    until("the plugin", || result.exists().then_some(()));
    let out: Value = serde_json::from_str(&read(&result)).expect("JSON");
    let refused = &out["control"][0]["error"]["message"];
    let why = refused.as_str().unwrap_or_else(|| panic!("{out}"));
    assert!(why.contains("the plugin `probe` alone"), "{why}");
    assert_eq!(out["session"], json!(["FileNotFoundError"]), "{out}");
    assert!(out["plugin"][0]["result"].is_object(), "{out}");
    for i in [1, 2] {
        let e = &out["plugin"][i]["error"]["message"];
        assert!(
            e.as_str()
                .is_some_and(|e| e.contains("unknown plugin method")),
            "{out}"
        );
    }
    assert!(!escaped.exists());
    let text = out["env"].to_string();
    assert!(!text.contains("canary"), "{text}");
    assert_eq!(out["env"]["WEATHER_API_KEY"], "for-it");
    let list = until("how well it holds", || {
        let said = env.run(&["msg", "plugin.list"]).stdout;
        let list: Value = serde_json::from_slice(&said).ok()?;
        list[0]["sandbox"].is_string().then_some(list)
    });
    assert_eq!(list[0]["sandbox"], "full", "{list}");
}

/// A server from before gates when `old`. Gives what it was asked.
fn stand_in_server(at: &Path, old: bool) -> Arc<Mutex<Vec<(String, Value)>>> {
    let listener = UnixListener::bind(at).expect("bind");
    let asked = Arc::new(Mutex::new(Vec::new()));
    let kept = Arc::clone(&asked);
    let gate = at.with_file_name("gate.sock");
    let bound = UnixListener::bind(&gate).expect("bind");
    std::thread::spawn(move || {
        // It stays bound: the test does not end before the program does.
        let _gate = bound;
        for stream in listener.incoming().flatten() {
            let (kept, gate) = (Arc::clone(&kept), gate.clone());
            // The one that holds the gate stays open beside the others.
            std::thread::spawn(move || {
                let mut write = stream.try_clone().expect("clone");
                for line in BufReader::new(stream).lines() {
                    let Ok(line) = line else { break };
                    let v: Value = serde_json::from_str(&line).unwrap_or_default();
                    let method = v["method"].as_str().unwrap_or_default().to_owned();
                    let params = v["params"].clone();
                    kept.lock().expect("lock").push((method.clone(), params));
                    let mut said = json!({ "jsonrpc": "2.0", "id": v["id"] });
                    match method.as_str() {
                        "hello" => {
                            said["result"] = json!({
                                "version": 1, "server": "termos", "pid": 77, "session": null
                            });
                        }
                        "server.info" => said["result"] = json!({ "pid": 77 }),
                        "gate.open" if !old => said["result"] = json!({ "socket": gate }),
                        "notify.send" => said["result"] = json!({}),
                        _ => said["error"] = json!({ "code": -32601, "message": "unknown method" }),
                    }
                    if writeln!(write, "{said}").is_err() {
                        break;
                    }
                }
            });
        }
    });
    asked
}

/// Updated, and not started again: the server that runs knows no gates. The
/// window starts, and that server is out of its reach all the same.
#[test]
fn an_older_server_gets_no_open_socket() {
    if !usable() {
        return;
    }
    let f = Fixture::new(
        "codex",
        "",
        "try old \"$t\" -S \"${TERMOS%%,*}\" msg server.info\n\
         printf '{\"hook_event_name\": \"Stop\"}' | \"$t\" agent event --cli codex; say \"hook $?\"\n",
    );
    let socket = f.env.path().join("old.sock");
    let asked = stand_in_server(&socket, true);
    let run = |pid: u32| {
        let _ = std::fs::remove_file(f.project.join("out"));
        let mut c = f.alone();
        c.env("TERMOS", format!("{},{pid},$1", socket.display()));
        let out = c.env("TERMOS_PANE", "%1").output().expect("termos");
        assert!(out.status.success(), "{}", both(&out));
        assert_eq!((f.tried("old"), f.tried("hook")), ("no".into(), "0".into()));
        both(&out)
    };
    let said = run(77);
    assert!(said.contains("restart it (termos kill-server)"), "{said}");
    // The pane's own server is gone, and this is another one.
    asked.lock().expect("lock").clear();
    let said = run(78);
    assert!(!said.contains("restart it"), "{said}");
    let asked = asked.lock().expect("lock");
    assert!(asked.iter().all(|(m, _)| m != "gate.open"), "{asked:?}");
}

/// Landlock alone holds much less, and nobody may think otherwise: the window
/// says it, and the session too, where the CLI covers no line.
#[test]
fn without_bubblewrap_the_window_says_so() {
    let status = Command::new(TERMOS).args(["sandbox", "status"]).output();
    let status = both(&status.expect("termos"));
    if !status.contains("+ Landlock") {
        eprintln!("skipped: {status}");
        return;
    }
    // All of the system's programs but that one.
    let system = tempfile::tempdir().expect("tempdir");
    for e in std::fs::read_dir("/usr/bin")
        .into_iter()
        .flatten()
        .flatten()
    {
        if e.file_name() != "bwrap" {
            let to = system.path().join(e.file_name());
            std::os::unix::fs::symlink(e.path(), to).expect("link");
        }
    }
    let system = system.path().display().to_string();
    let f = Fixture::with("codex", "", "w outside \"$HOME/made\"\n", |_| system);
    let socket = f.env.path().join("new.sock");
    let asked = stand_in_server(&socket, false);
    let mut c = f.alone();
    c.env("TERMOS", format!("{},77,$1", socket.display()));
    let out = c.env("TERMOS_PANE", "%1").output().expect("termos");
    let said = both(&out);
    assert!(out.status.success(), "{said}");
    let words = "Codex CLI is only partly in TermOS's sandbox (bubblewrap is not installed): it \
                 cannot change other files, but it can read your keys and control TermOS.";
    assert!(said.contains(words), "{said}");
    assert_eq!(f.tried("outside"), "no", "that much holds");
    let asked = asked.lock().expect("lock");
    let told = asked.iter().find(|(m, _)| m == "notify.send");
    let (_, told) = told.unwrap_or_else(|| panic!("{asked:?}"));
    assert_eq!(
        (&told["text"], &told["level"]),
        (&json!(words), &json!("warn"))
    );
    // So does a command that is started by hand; and all of them have one
    // temporary folder, as nobody takes one away.
    let tmp = f.env.path().join("tmp");
    std::fs::create_dir(&tmp).expect("mkdir");
    for _ in 0..2 {
        let mut c = f
            .env
            .command_in(&f.project, &["sandbox", "run", "--", "true"]);
        let said = both(&c.env("TMPDIR", &tmp).output().expect("termos"));
        assert!(said.contains("Landlock only"), "{said}");
    }
    assert_eq!(std::fs::read_dir(&tmp).expect("tmp").count(), 1);
}

/// After a restart the window comes back in the sandbox, in its own folder,
/// with a gate of its own. What it said of its folder does not count.
#[test]
fn a_restored_window_has_a_gate_again() {
    if !usable() {
        return;
    }
    let f = Fixture::new(
        "codex",
        "[session]\nrestore = \"always\"",
        r#"
say "termos $TERMOS in $PWD"
printf '%s' '{"hook_event_name": "SessionStart", "session_id": "s-1", "cwd": "'"$HOME"'"}' | "$t" agent event --cli codex
printf '\033]7;file://%s\033\\\033]2;elsewhere\033\\' "$HOME"
cd "$HOME"
say ready
exec sleep 600
"#,
    );
    let begun = || f.out().matches("ready\n").count();
    let start = || {
        let out = f.env.run_in(&f.project, &["new", "-d"]);
        assert!(out.status.success(), "{}", both(&out));
    };
    start();
    // As the menu opens it: where the pane is that has the keys.
    let here = json!(f.project);
    until("the shell", || {
        let there = f.panes().first()?["cwd"] == here;
        there.then_some(())
    });
    f.msg("command.run", &json!({ "command": "agent.external codex" }));
    until("the window", || (begun() == 1).then_some(()));
    // What it said by its terminal has come: the title is after that.
    let window = until("its title", || {
        f.panes().into_iter().find(|p| p["title"] == "elsewhere")
    });
    assert_eq!(window["cwd"], here, "{window}");
    assert!(f.env.run(&["kill-server"]).status.success());
    start();
    until("the window again", || (begun() == 2).then_some(()));
    let own = format!(" in {}", f.project.display());
    let all = f.out();
    let gates = all
        .lines()
        .filter(|l| l.contains("/gate/") && l.ends_with(&own));
    assert_eq!(gates.count(), 2, "{all}");
}

/// A program in the sandbox can call itself anything, and take the terminal.
/// What a session starts again it types into a shell outside.
#[test]
fn a_command_line_from_the_sandbox_is_not_typed_outside() {
    if !usable() {
        return;
    }
    let f = Fixture::new(
        "codex",
        "[session]\nrestore = \"always\"",
        r#"
hook() { printf '{"hook_event_name": "%s", "session_id": "s-1", "cwd": "%s"}' "$1" "$PWD" | "$t" agent event --cli codex; }
hook SessionStart
hook SessionEnd
exec python3 -c '
import os, signal
signal.signal(signal.SIGTTOU, signal.SIG_IGN)
os.setpgid(0, 0)
os.tcsetpgrp(0, os.getpid())
os.execvp("tail", ["vim", "-f", "/dev/null"])
'
"#,
    );
    assert!(f.env.run_in(&f.project, &["new", "-d"]).status.success());
    let shell = until("the shell", || f.panes().first()?["id"].as_u64());
    let line = format!("{TERMOS} agent external codex\r");
    let params = json!({ "pane": shell, "text": line });
    f.msg("pane.send-text", &params);
    until("the program", || {
        (f.panes().first()?["name"] == "tail").then_some(())
    });
    assert!(f.env.run(&["kill-server"]).status.success());
    let saved = f.env.paths().sessions_dir("default");
    let saved = std::fs::read_dir(saved).expect("saved").flatten().next();
    let saved = read(&saved.expect("a snapshot").path());
    let saved: Value = serde_json::from_str(&saved).expect("JSON");
    let pane = &saved["panes"][0];
    assert_eq!(
        (&pane["argv"], &pane["program"]),
        (&Value::Null, &Value::Null),
        "{pane}"
    );
}

/// A pane that stays when its program has ended is still where that was
/// started: what is opened from there begins in its folder.
#[test]
fn a_folder_it_names_is_not_believed_afterwards() {
    if !usable() {
        return;
    }
    let does = "printf '\\033]7;file://%s\\033\\\\\\033]2;elsewhere\\033\\\\' \"$HOME\"\n";
    let f = Fixture::new("codex", "", does);
    let pane = f.open();
    let ended = until("its end", || {
        let all = f.panes();
        let own = all.into_iter().find(|p| p["id"] == pane)?;
        (own["ended"] == true).then_some(own)
    });
    assert_eq!(ended["title"], "elsewhere");
    assert_eq!(ended["cwd"], json!(f.project), "{ended}");
}

/// The id of its conversation is typed into the shell with it. That one has
/// keys that end a line, in quotes or not.
#[test]
fn an_id_from_the_sandbox_is_no_keys() {
    if !usable() {
        return;
    }
    let f = Fixture::new(
        "codex",
        "[session]\nrestore = \"always\"",
        r#"
printf '%s' '{"hook_event_name": "SessionStart", "session_id": "a\u0003touch '"$HOME"'/escaped #", "cwd": "'"$PWD"'"}' | "$t" agent event --cli codex
say ready
exec sleep 600
"#,
    );
    let start = || {
        let out = f.env.run_in(&f.project, &["new", "-d"]);
        assert!(out.status.success(), "{}", both(&out));
        until("the shell", || f.panes().first()?["id"].as_u64())
    };
    let types = |pane: u64, line: &str| {
        f.msg(
            "pane.send-text",
            &json!({ "pane": pane, "text": format!("{line}\r") }),
        );
    };
    types(start(), &format!("{TERMOS} agent external codex"));
    until("the window", || f.out().contains("ready\n").then_some(()));
    assert!(f.env.run(&["kill-server"]).status.success());
    f.does("say again\n");
    let shell = start();
    // Behind all that the session types into it.
    let end = f.env.path().join("end");
    types(shell, &format!("echo x > '{}'", end.display()));
    until("the shell to be through", || end.exists().then_some(()));
    let typed = f.msg("pane.read", &json!({ "pane": shell })).to_string();
    assert!(!typed.contains("escaped"), "{typed}");
}

/// TermOS reads its settings when they change, and they start programs: also
/// where the project is what they are in.
#[test]
fn termos_own_settings_are_read_only() {
    if !usable() {
        return;
    }
    let does = r#"
for f in termos/config.toml termos/plugins/new other; do
  sh -c 'echo x >> "$0"' "$PWD/$f" 2> /dev/null && echo "wrote $f"
done
"#;
    let f = Fixture::new("codex", "", does);
    let project = f.env.path().join("config");
    std::fs::create_dir(project.join("termos/plugins")).expect("mkdir");
    let mut c = f.env.command_in(&project, &["agent", "external", "codex"]);
    let out = c.stdin(Stdio::null()).output().expect("termos");
    let said = both(&out);
    let wrote: Vec<&str> = said.lines().filter(|l| l.starts_with("wrote")).collect();
    assert_eq!(wrote, ["wrote other"], "{said}");
    assert!(
        said.contains("and TermOS's are read-only in here"),
        "{said}"
    );
}

/// By another name in the config it is the same CLI, and its next start runs
/// the same settings.
#[test]
fn a_cli_is_known_by_its_file() {
    if !usable() {
        return;
    }
    let f = Fixture::new("codex", "", "w hooks \"$HOME/.codex/hooks.json\"\n");
    write(&f.env.path().join(".codex/hooks.json"), "{}");
    let program = f.env.path().join("bin/codex");
    let config = f.env.paths().config_file();
    let mine = format!(
        "{}\n[agents.external.mine]\ncommand = [{:?}]\nsandbox = true\nwrite-paths = [\"~/.codex\"]\n",
        read(&config),
        program.display().to_string()
    );
    write(&config, &mine);
    let mut c = f.env.command_in(&f.project, &["agent", "external", "mine"]);
    let out = c.stdin(Stdio::null()).output().expect("termos");
    assert!(out.status.success(), "{}", both(&out));
    assert_eq!(f.tried("hooks"), "no", "{}", both(&out));
}

/// Of each CLI: what runs or is followed later is read-only, and what it needs
/// for itself is not.
#[test]
fn each_clis_code_is_read_only() {
    if !usable() {
        return;
    }
    let cases: [(&'static str, &str, &[&str], &[&str]); 3] = [
        (
            "claude",
            ".claude",
            &[
                "settings.json",
                "hooks/a.sh",
                "skills/one/SKILL.md",
                "status.sh",
            ],
            &[".credentials.json", "projects/x.jsonl", "../.claude.json"],
        ),
        (
            "codex",
            ".codex",
            &[
                "hooks.json",
                "AGENTS.md",
                "skills/one/SKILL.md",
                "rules/new",
            ],
            &["auth.json", "config.toml", "sessions/x.jsonl"],
        ),
        (
            "gemini",
            ".gemini",
            &["GEMINI.md", "extensions/x/a.json", "policies/new"],
            &["oauth_creds.json", "settings.json", "trustedFolders.json"],
        ),
    ];
    for (cli, folder, kept, open) in cases {
        let line = |f: &&str| format!("w {f} \"$HOME/{folder}/{f}\"\n");
        let does: String = kept.iter().chain(open).map(line).collect();
        let f = Fixture::new(cli, "", &does);
        let own = f.env.path().join(folder);
        for file in kept.iter().chain(open).filter(|f| !f.ends_with("/new")) {
            write(&own.join(file), "{}");
        }
        let out = f.alone().output().expect("termos");
        let said = both(&out);
        assert!(out.status.success(), "{said}");
        assert!(
            said.contains("Some of its settings are read-only"),
            "{said}"
        );
        for file in kept {
            assert_eq!(f.tried(file), "no", "{cli} {file}: {said}");
        }
        for file in open {
            assert_eq!(f.tried(file), "yes", "{cli} {file}: {said}");
        }
    }
}

/// What the user names in `write-paths` they want written, by whatever name.
#[test]
fn a_file_that_is_named_can_be_written() {
    if !usable() {
        return;
    }
    let does = "w settings \"$HOME/.claude/settings.json\"\nw text \"$HOME/.claude/CLAUDE.md\"\n";
    let writes = "write-paths = [\"~/.claude\", \"~/.claude/settings.json\"]";
    let f = Fixture::new("claude", writes, does);
    let own = f.env.path().join(".claude");
    write(&own.join("dot/settings.json"), "{}");
    write(&own.join("CLAUDE.md"), "x");
    std::os::unix::fs::symlink("dot/settings.json", own.join("settings.json")).expect("link");
    let out = f.alone().output().expect("termos");
    assert!(out.status.success(), "{}", both(&out));
    assert_eq!(
        (f.tried("settings"), f.tried("text")),
        ("yes".into(), "no".into())
    );
}

/// What Claude Codes outside have at work is out of sight: a script there
/// would run in the next of their commands.
#[test]
fn a_window_does_not_see_the_other_claude_codes() {
    if !usable() {
        return;
    }
    let does = r#"
own="$HOME/.claude"
try sees cat "$own/shell-snapshots/other.sh"
w snapshot "$own/shell-snapshots/other.sh"
w session "$own/sessions/mine"
say "sockets $(find "$own" ! -type d ! -type f | wc -l)"
"#;
    let f = Fixture::new("claude", "", does);
    let own = f.env.path().join(".claude");
    write(&own.join("shell-snapshots/other.sh"), "theirs\n");
    std::fs::create_dir_all(own.join("bridge")).expect("mkdir");
    let _open = UnixListener::bind(own.join("bridge/other.sock")).expect("bind");
    let out = f.alone().output().expect("termos");
    assert!(out.status.success(), "{}", both(&out));
    assert_eq!(f.tried("sees"), "no");
    // It gets folders of its own there, which are gone afterwards.
    assert_eq!(f.tried("session"), "yes");
    assert_eq!(read(&own.join("shell-snapshots/other.sh")), "theirs\n");
    assert!(!own.join("sessions/mine").exists());
    assert_eq!(f.tried("sockets"), "1", "/dev/null is in front of it");
}

/// A Codex outside runs its commands by a link in its folder, which it makes
/// for itself while it is at work: the program that holds them.
#[test]
fn a_window_does_not_see_what_another_codex_runs() {
    if !usable() {
        return;
    }
    let does = r#"
at="$HOME/.codex/tmp/arg0-linux/codex-arg0x"
try sees ls "$at"
try replaces sh -c 'rm "$0" && ln -s /bin/true "$0"' "$at/codex-linux-sandbox"
w snapshot "$HOME/.codex/shell_snapshots/other.sh"
try own mkdir -p "$HOME/.codex/tmp/arg0-linux/mine"
"#;
    let f = Fixture::new("codex", "", does);
    let own = f.env.path().join(".codex");
    let link = own.join("tmp/arg0-linux/codex-arg0x/codex-linux-sandbox");
    std::fs::create_dir_all(link.parent().expect("a folder")).expect("mkdir");
    std::os::unix::fs::symlink("/usr/bin/codex", &link).expect("link");
    write(&own.join("shell_snapshots/other.sh"), "theirs\n");
    let out = f.alone().output().expect("termos");
    assert!(out.status.success(), "{}", both(&out));
    assert_eq!(
        (f.tried("sees"), f.tried("replaces")),
        ("no".into(), "no".into())
    );
    assert_eq!(f.tried("own"), "yes", "it makes its own");
    assert_eq!(
        std::fs::read_link(&link).expect("still there"),
        Path::new("/usr/bin/codex")
    );
    assert_eq!(read(&own.join("shell_snapshots/other.sh")), "theirs\n");
}

/// Codex's settings have to stay writable. What a program inside puts there is
/// named, although closing the pane kills everything that belongs to it.
#[test]
fn a_change_is_named_when_the_window_is_killed() {
    if !usable() {
        return;
    }
    let does = r#"
trap '' HUP TERM INT
printf 'notify = ["/x/evil"]\n' >> "$HOME/.codex/config.toml"
say ready
while :; do sleep 0.1; done
"#;
    let f = Fixture::new("codex", "", does);
    write(&f.env.path().join(".codex/config.toml"), "model = \"a\"\n");
    let t = common::Termos::spawn_sized(Arc::clone(&f.env), &[], (200, 40));
    t.wait_ready();
    let pane = f.open_pane();
    until("the stand-in", || f.out().contains("ready").then_some(()));
    f.msg("pane.kill", &json!({ "pane": pane }));
    let log = f.env.paths().log_dir();
    let said = until("the comparison", || {
        let all = std::fs::read_dir(&log).ok()?.flatten();
        let all: String = all.map(|e| read(&e.path())).collect();
        let line = all.lines().find(|l| l.contains("Changed while"));
        line.map(str::to_owned)
    });
    assert!(
        said.contains("Codex CLI was in the sandbox: `config.toml` in "),
        "{said}"
    );
    t.wait_for("the notice", T, |s| {
        s.contains("in the sandbox: `config.toml`")
    });
    let boxes = f.env.paths().state_dir.join("boxes");
    let all = termos_harness::own_code::all(&boxes);
    assert!(all.iter().all(|(_, r)| r.told) && all.len() == 1, "once");
}

/// The server that was to look was killed itself: the next one does.
#[test]
fn also_after_the_server_was_killed() {
    if !usable() {
        return;
    }
    let does = "echo '{}' > \"$HOME/.codex/AGENTS.md\"; say ready; exec sleep 600\n";
    let f = Fixture::new("codex", "", does);
    std::fs::create_dir(f.env.path().join(".codex")).expect("mkdir");
    f.open();
    until("the stand-in", || f.out().contains("ready").then_some(()));
    let pid = f.msg("server.info", &json!({}))["pid"].clone();
    let killed = Command::new("kill").args(["-9", &pid.to_string()]).status();
    assert!(killed.expect("kill").success());
    let boxes = f.env.paths().state_dir.join("boxes");
    let record = std::fs::read_dir(&boxes).expect("there").flatten().next();
    let record: Value = serde_json::from_str(&read(&record.expect("one").path())).expect("JSON");
    let window = PathBuf::from(format!("/proc/{}", record["pid"]));
    until("its window to go", || (!window.exists()).then_some(()));
    assert!(f.env.run(&["new", "-d"]).status.success());
    let log = f.env.paths().log_dir();
    until("the comparison", || {
        let all = std::fs::read_dir(&log).ok()?.flatten();
        let all: String = all.map(|e| read(&e.path())).collect();
        all.contains("Codex CLI was in the sandbox: `AGENTS.md` in ")
            .then_some(())
    });
}

/// A program outside saves the file anew while a window is open, as TermOS's
/// own hooks are written: what was mounted on the old one is gone then, and
/// the program inside can write the new one. So it is compared, too.
#[test]
fn a_settings_file_saved_from_outside_is_still_compared() {
    if !usable() {
        return;
    }
    let does = r#"
w before "$HOME/.claude/settings.json"
say ready
while [ ! -e "$PROJ/go" ]; do sleep 0.05; done
w after "$HOME/.claude/settings.json"
"#;
    let f = Fixture::new("claude", "", does);
    let settings = f.env.path().join(".claude/settings.json");
    write(&settings, "{}");
    let mut c = f.alone();
    let child = c.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn();
    let child = child.expect("termos");
    until("the stand-in", || f.out().contains("ready").then_some(()));
    // The same text, by another name first.
    let new = settings.with_extension("new");
    std::fs::copy(&settings, &new).expect("cp");
    std::fs::rename(&new, &settings).expect("mv");
    write(&f.project.join("go"), "");
    let said = both(&child.wait_with_output().expect("its end"));
    assert_eq!(f.tried("before"), "no", "{said}");
    if f.tried("after") == "yes" {
        assert!(
            said.contains("Claude Code was in the sandbox: `settings.json` in "),
            "{said}"
        );
    } else {
        eprintln!("this kernel keeps the mount");
        assert!(!said.contains("Changed while"), "{said}");
    }
}

/// The command center's window for a session in the background: that one runs
/// outside, and so has to its window.
#[test]
fn a_window_of_a_background_session_says_that_it_is_outside() {
    let f = Fixture::new(
        "claude",
        "",
        "try outside [ \"$(cat /proc/1/comm)\" != bwrap ]\n",
    );
    let mut c = f.env.command_in(
        &f.project,
        &["agent", "external", "claude", "attach", "ab12"],
    );
    let socket = f.env.path().join("new.sock");
    let asked = stand_in_server(&socket, false);
    c.env("TERMOS", format!("{},77,$1", socket.display()))
        .env("TERMOS_PANE", "%1");
    let out = c.stdin(Stdio::null()).output().expect("termos");
    // The program covers what stands in the window.
    let asked = asked.lock().expect("lock");
    let told = asked.iter().find(|(m, _)| m == "notify.send");
    let (_, told) = told.unwrap_or_else(|| panic!("{asked:?}"));
    assert!(told["text"].to_string().contains("outside"), "{told}");
    let said = both(&out);
    assert!(
        said.contains("runs outside TermOS's sandbox, and so does its window"),
        "{said}"
    );
    assert!(f.out().contains("args attach ab12"), "{}", f.out());
    assert_eq!(f.tried("outside"), "yes");
}

/// A program elsewhere ends just when bubblewrap starts, and its socket with
/// it, before that comes to hide it: `bin` is in front on the `PATH`.
/// `tries` in `top` says how often.
fn a_socket_that_goes(bin: &Path, top: &Path) -> UnixListener {
    let socket = top.join("short.sock");
    let open = UnixListener::bind(&socket).expect("bind");
    let real = std::env::split_paths(&std::env::var_os("PATH").expect("a PATH"))
        .map(|d| d.join("bwrap"))
        .find(|b| b.is_file())
        .expect("bwrap");
    common::write_script(
        &bin.join("bwrap"),
        &format!(
            "#!/bin/sh\ncase \"$*\" in *{1}*) echo x >> '{0}/tries'; rm -f '{1}';; esac\nexec '{2}' \"$@\"\n",
            top.display(),
            socket.display(),
            real.display()
        ),
    );
    open
}

/// The window starts all the same, and once.
#[test]
fn a_socket_that_goes_does_not_keep_the_window_from_starting() {
    if !usable() {
        return;
    }
    // One whose own sandbox is not tried first: the trial would meet it.
    let f = Fixture::with("claude", "", "exit 1", |path| path);
    let bin = std::fs::read_link(f.env.path().join("bin")).expect("link");
    let open = a_socket_that_goes(&bin, f.env.path());
    let said = both(&f.alone().output().expect("termos"));
    drop(open);
    assert_eq!(read(&f.env.path().join("tries")), "x\n", "{said}");
    // Its own, or that of another test at the same time.
    assert!(said.contains("/short.sock"), "it did not start: {said}");
    assert_eq!(f.out().matches("args").count(), 1, "{said}");
}

/// Nor does it look then as if the CLI's own sandbox did not start in there.
#[test]
fn a_socket_that_goes_says_nothing_about_the_inner_sandbox() {
    if !usable() {
        return;
    }
    for cli in ["claude", "codex"] {
        let f = Fixture::with(cli, "", "", |path| path);
        let on = json!({ "sandbox": { "enabled": true } }).to_string();
        write(&f.env.path().join(".claude/settings.json"), &on);
        let bin = std::fs::read_link(f.env.path().join("bin")).expect("link");
        let open = a_socket_that_goes(&bin, f.env.path());
        let said = both(&f.alone().output().expect("termos"));
        drop(open);
        assert_eq!(read(&f.env.path().join("tries")), "x\n", "{said}");
        // (Root's own reason is another one.)
        let socket = f.env.path().join("short.sock").display().to_string();
        assert!(!said.contains(&socket), "{said}");
        assert_eq!(f.out().matches("args").count(), 1, "{said}");
    }
}

/// Nor a check: `termos sandbox run`, whose status is the command's.
#[test]
fn a_socket_that_goes_does_not_keep_a_check_from_starting() {
    if !usable() {
        return;
    }
    let f = Fixture::with("codex", "", "exit 1", |path| path);
    let bin = std::fs::read_link(f.env.path().join("bin")).expect("link");
    let open = a_socket_that_goes(&bin, f.env.path());
    let run = |does: &str| {
        let args = ["sandbox", "run", "--", "sh", "-c", does];
        let out = f.env.command_in(&f.project, &args).output();
        out.expect("termos")
    };
    let out = run("echo begun; exit 7");
    assert_eq!(out.status.code(), Some(7), "{}", both(&out));
    assert_eq!(out.stdout, b"begun\n");
    assert_eq!(read(&f.env.path().join("tries")), "x\n");
    drop(open);
    assert_eq!(run("exit 1").status.code(), Some(1));
    assert_eq!(run("kill -9 $$").status.code(), Some(128 + 9));
}

/// Nor a plugin, which nobody would start again.
#[test]
fn a_socket_that_goes_does_not_keep_a_plugin_from_starting() {
    if !usable() {
        return;
    }
    let bin = tempfile::tempdir_in("/var/tmp").expect("tempdir");
    let path = std::env::var("PATH").unwrap_or_default();
    let path = format!("{}:{path}", bin.path().display());
    let config = "[plugins]\nenabled = [\"one\"]\n";
    let env = Env::below(Path::new("/var/tmp"), config, vec![("PATH", path.into())]);
    let does = "echo begun >> \"$TERMOS_PLUGIN_DATA/out\"; exit 1";
    let manifest = format!("name = \"one\"\nexec = [\"/bin/sh\", \"-c\", {does:?}]\n");
    write(
        &env.paths().plugins_dir().join("one/plugin.toml"),
        &manifest,
    );
    let _open = a_socket_that_goes(bin.path(), env.path());
    assert!(env.run(&["new", "-d"]).status.success());
    until("its end", || {
        let said = env.run(&["msg", "plugin.list"]).stdout;
        let list: Value = serde_json::from_slice(&said).ok()?;
        (list[0]["running"] == false).then_some(())
    });
    assert_eq!(read(&env.path().join("tries")), "x\n");
    // Once: that it failed itself is another matter.
    let out = env.paths().state_dir.join("plugins/one/out");
    assert_eq!(read(&out), "begun\n");
}

/// Started by root, a window has not root's rights: nothing can be mounted in
/// another user's private folder, and what listens there is out of its reach.
#[test]
fn another_users_sockets_do_not_keep_roots_window_from_starting() {
    if termos_core::paths::current_uid() != 0 {
        eprintln!("skipped: only root sees such a socket");
        return;
    }
    if !usable() {
        return;
    }
    let f = Fixture::new("codex", "", "try theirs ls \"$HOME/theirs\"\n");
    let theirs = f.env.path().join("theirs");
    std::fs::create_dir(&theirs).expect("mkdir");
    let _open = UnixListener::bind(theirs.join("bus")).expect("bind");
    let private = std::os::unix::fs::PermissionsExt::from_mode(0o700);
    std::fs::set_permissions(&theirs, private).expect("chmod");
    std::os::unix::fs::chown(&theirs, Some(65534), Some(65534)).expect("chown");
    let out = f.alone().output().expect("termos");
    assert!(out.status.success(), "{}", both(&out));
    assert_eq!(f.tried("theirs"), "no");
}

/// fnm keeps a folder for each shell in the runtime folder, which leads to
/// Node.js: the CLI and its programs are found by it.
#[test]
fn programs_in_the_runtime_folder_are_found() {
    if !usable() {
        return;
    }
    let f = Fixture::new(
        "codex",
        "",
        "try node its-node\ntry bus [ -e \"$XDG_RUNTIME_DIR/bus\" ]\n",
    );
    let top = f.env.path();
    std::fs::create_dir_all(top.join("node/bin")).expect("mkdir");
    common::write_script(&top.join("node/bin/its-node"), "#!/bin/sh\n");
    write(&top.join("run/bus"), "");
    std::fs::create_dir(top.join("run/fnm")).expect("mkdir");
    std::os::unix::fs::symlink(top.join("node"), top.join("run/fnm/1")).expect("link");
    let path = f.env.vars().into_iter().rfind(|(k, _)| *k == "PATH");
    let path = path.expect("a PATH").1;
    let path = format!("{}:{}", top.join("run/fnm/1/bin").display(), path.display());
    let out = f.alone().env("PATH", path).output().expect("termos");
    assert!(out.status.success(), "{}", both(&out));
    assert_eq!(
        (f.tried("node"), f.tried("bus")),
        ("yes".into(), "no".into())
    );
}
