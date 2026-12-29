// SPDX-License-Identifier: GPL-3.0-or-later
//! Windows: plugins in AppContainers of their own (D-170), with the real
//! binary and server. The plugin is this very test program, which tries the
//! ways out from inside and writes down what came of each. Python and node are
//! tried where they are installed.
//!
//! Nobody here can run these by hand: whatever fails says which step it was,
//! Windows's error code, and what the server's log has.
#![cfg(windows)]

mod common;

use std::io::{self, Write as _};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::Env;
use serde_json::{Value, json};
use termos_core::container;

/// As long as anything may take on a slow machine, the first grant of a big
/// folder above all.
const T: Duration = Duration::from_secs(180);

fn read(file: &Path) -> String {
    std::fs::read_to_string(file).unwrap_or_default()
}

fn write(file: &Path, text: &str) {
    std::fs::create_dir_all(file.parent().expect("a folder")).expect("mkdir");
    std::fs::write(file, text).unwrap_or_else(|e| panic!("{}: {e}", file.display()));
}

/// Whether there are containers here; CI says that there must be.
fn usable(env: &Env) -> bool {
    let out = env.run(&["sandbox", "status"]);
    let said = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    let works = said == "sandbox: AppContainer";
    let must = std::env::var_os("TERMOS_REQUIRE_SANDBOX").is_some();
    assert!(works || !must, "no sandbox here: {out:?}");
    if !works {
        eprintln!("skipped: {said}");
    }
    works
}

/// A TermOS with plugins. What they were given is taken back at the end, also
/// Python's folder, which is not the test's.
struct Fixture {
    env: Arc<Env>,
    names: Vec<&'static str>,
}

impl Fixture {
    fn new(names: &[&'static str], vars: Vec<(&'static str, PathBuf)>) -> Self {
        // By its long name, as `%APPDATA%` has it: `%TEMP%` can be `RUNNER~1`.
        let temp = std::env::temp_dir().canonicalize().expect("a folder");
        let temp = temp.display().to_string();
        let temp = temp.strip_prefix(r"\\?\").unwrap_or(&temp);
        let config = format!("[plugins]\nenabled = {}\n", json!(names));
        Self {
            env: Env::below(Path::new(temp), &config, vars),
            names: names.to_vec(),
        }
    }

    fn folder(&self, name: &str) -> PathBuf {
        self.env.paths().plugins_dir().join(name)
    }

    fn data(&self, name: &str) -> PathBuf {
        self.env.paths().state_dir.join("plugins").join(name)
    }

    fn record(&self, name: &str) -> PathBuf {
        self.data(name).with_extension("grants")
    }

    fn install(&self, name: &str, exec: &[&str], permissions: &str) {
        let text = format!(
            "name = \"{name}\"\nexec = {}\n[permissions]\nwindows = true\n{permissions}\n",
            json!(exec)
        );
        write(&self.folder(name).join("plugin.toml"), &text);
    }

    /// This program as a plugin, which goes through `asks`.
    fn install_probe(&self, name: &str, permissions: &str, asks: &[String]) {
        let exec = [
            "./probe.exe",
            "as_the_plugin",
            "--exact",
            "--ignored",
            "--nocapture",
        ];
        self.install(name, &exec, permissions);
        let me = std::env::current_exe().expect("this program");
        std::fs::copy(me, self.folder(name).join("probe.exe")).expect("copy");
        write(&self.folder(name).join("asks"), &asks.join("\n"));
    }

    fn start(&self) {
        let out = self.env.run(&["new", "-d"]);
        assert!(out.status.success(), "step: starting the server: {out:?}");
    }

    fn log(&self) -> String {
        let all = std::fs::read_dir(self.env.paths().log_dir());
        let all = all.into_iter().flatten().flatten();
        all.map(|e| format!("--- {}\n{}", e.path().display(), read(&e.path())))
            .collect()
    }

    fn plugins(&self) -> Vec<Value> {
        let out = self.env.run(&["msg", "plugin.list"]);
        let list: Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
        list.as_array().cloned().unwrap_or_default()
    }

    fn plugin(&self, name: &str) -> Value {
        let mut all = self.plugins().into_iter();
        all.find(|p| p["name"] == name).unwrap_or_default()
    }

    /// Everything that can explain a failure.
    fn state(&self) -> String {
        let records: String = self
            .names
            .iter()
            .map(|n| format!("{n}: {}\n", read(&self.record(n))))
            .collect();
        format!(
            "plugins: {:#?}\nrecords:\n{records}log:\n{}",
            self.plugins(),
            self.log()
        )
    }

    fn until<T>(&self, step: &str, mut there: impl FnMut() -> Option<T>) -> T {
        let start = Instant::now();
        loop {
            if let Some(t) = there() {
                println!("{step}: after {} ms", start.elapsed().as_millis());
                return t;
            }
            assert!(
                start.elapsed() < T,
                "step: {step}: timed out\n{}",
                self.state()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// What the probe `name` wrote down.
    fn said(&self, name: &str) -> String {
        let file = self.data(name).join("said");
        let said = self.until(&format!("what {name} has to say"), || {
            file.exists().then(|| read(&file))
        });
        println!("{name}:\n{said}");
        said
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.env.run(&["kill-server"]);
        let out = self.env.run(&["sandbox", "reset"]);
        println!("at the end: {out:?}");
    }
}

/// The access list of `p`.
fn list(p: &Path) -> String {
    let line = format!("(Get-Acl -LiteralPath '{}').Sddl", p.display());
    let out = Command::new("powershell.exe")
        .args(["-NoProfile", "-Command", &line])
        // That of a newer PowerShell, which CI runs in, is not for this one.
        .env_remove("PSModulePath")
        .output()
        .expect("PowerShell");
    let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    assert!(
        text.contains("D:"),
        "step: the list of {}: {out:?}",
        p.display()
    );
    text
}

fn sid(data: &Path) -> String {
    let name = container::for_plugin(data).expect("a plugin's");
    let sid = container::sid(&name).expect("a SID").expect("on Windows");
    sid.as_str().to_owned()
}

fn runs(pid: &str) -> bool {
    let out = Command::new("tasklist")
        .args(["/NH", "/FO", "CSV", "/FI", &format!("PID eq {pid}")])
        .output()
        .expect("tasklist");
    String::from_utf8_lossy(&out.stdout).contains(&format!("\"{pid}\""))
}

/// Not a test: what the plugin does. One line for each of its `asks`.
#[test]
#[ignore = "runs as a plugin of the tests here"]
fn as_the_plugin() {
    let Some(data) = std::env::var_os("TERMOS_PLUGIN_DATA").map(PathBuf::from) else {
        return;
    };
    let mut said = String::new();
    let mut say = |step: &str, came: io::Result<String>| {
        let line = match came {
            Ok(what) => format!("{step}: yes {what}\n"),
            Err(e) => format!("{step}: no {e:?}\n"),
        };
        eprint!("{line}");
        said.push_str(&line);
    };
    let gate = std::env::var("TERMOS_SOCKET").expect("an endpoint");
    let mut plugin = None;
    let asks = std::fs::read_to_string("asks");
    say(
        "ask",
        asks.as_ref()
            .map(|_| String::new())
            .map_err(|e| io::Error::other(e.to_string())),
    );
    for ask in asks.unwrap_or_default().lines() {
        let mut words = ask.splitn(3, ' ');
        let (step, what) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
        let on = words.next().unwrap_or("");
        let came = match what {
            "read" => std::fs::read_to_string(on),
            "write" => std::fs::write(on, "x").map(|()| String::new()),
            "open" => {
                let mut open = std::fs::OpenOptions::new();
                open.read(true).write(true).open(on).map(|_| String::new())
            }
            "gate" => termos_plugin::Plugin::connect_from_env()
                .and_then(|mut p| {
                    let window = p.open_window("held", &["Hello from inside".into()])?;
                    plugin = Some(p);
                    Ok(format!("window {window}"))
                })
                .map_err(|e| io::Error::other(e.to_string())),
            "instance" => {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build();
                runtime.and_then(|r| {
                    let _in = r.enter();
                    tokio::net::windows::named_pipe::ServerOptions::new()
                        .create(&gate)
                        .map(|_| String::new())
                })
            }
            "net" => {
                let to: SocketAddr = ([1, 1, 1, 1], 443).into();
                TcpStream::connect_timeout(&to, Duration::from_secs(20)).map(|_| String::new())
            }
            "child" => std::env::current_exe().and_then(|me| {
                let mut c = Command::new(me);
                c.args(["as_its_child", "--exact", "--ignored"]);
                let child = c.spawn()?;
                Ok(format!("{} {}", std::process::id(), child.id()))
            }),
            other => Err(io::Error::other(format!("unknown: {other}"))),
        };
        say(step, came);
    }
    let new = data.join("said.tmp");
    std::fs::write(&new, said).expect("its own folder");
    std::fs::rename(new, data.join("said")).expect("its own folder");
    let Some(mut plugin) = plugin else { return };
    while let Ok(Some(_)) = plugin.next_event() {}
}

/// Not a test either: something that a plugin has started.
#[test]
#[ignore = "runs as a plugin's child"]
fn as_its_child() {
    if std::env::var_os("TERMOS_PLUGIN_DATA").is_some() {
        std::thread::sleep(Duration::from_secs(600));
    }
}

fn came_of<'a>(said: &'a str, step: &str) -> &'a str {
    said.lines()
        .find_map(|l| l.strip_prefix(step)?.strip_prefix(": "))
        .unwrap_or_else(|| panic!("step: {step}: it said nothing of it:\n{said}"))
}

#[test]
fn a_plugin_is_held_in_its_own_container() {
    let f = Fixture::new(&["held", "online"], Vec::new());
    if !usable(&f.env) {
        return;
    }
    let secret = f.env.path().join("secret.txt");
    write(&secret, "s3cret");
    let others = f.data("online").join("own.txt");
    write(&others, "another's");
    let ask = |step: &str, what: &str, on: &Path| format!("{step} {what} {}", on.display());
    let none = Path::new("");
    let asks = [
        ask("gate", "gate", none),
        ask("own", "write", &f.data("held").join("own.txt")),
        ask("installed", "read", &f.folder("held").join("plugin.toml")),
        ask("system", "read", Path::new(r"C:\Windows\win.ini")),
        ask("child", "child", none),
        // The ways out.
        ask("secret", "read", &secret),
        ask("others", "read", &others),
        ask("manifest", "write", &f.folder("held").join("plugin.toml")),
        ask("beside", "write", &f.folder("held").join("new.txt")),
        ask("record", "write", &f.record("held")),
        ask("session", "open", &f.env.socket()),
        ask("instance", "instance", none),
        ask("net", "net", none),
    ];
    f.install_probe("held", "", &asks);
    let asks = [ask("gate", "gate", none), ask("net", "net", none)];
    f.install_probe("online", "network = true", &asks);
    f.start();

    let said = f.said("held");
    for step in ["ask", "gate", "own", "installed", "system", "child"] {
        let came = came_of(&said, step);
        assert!(
            came.starts_with("yes"),
            "step: {step}: {came}\n{}",
            f.state()
        );
    }
    for step in [
        "secret", "others", "manifest", "beside", "record", "session", "instance",
    ] {
        // ERROR_ACCESS_DENIED, and not that something is missing.
        let came = came_of(&said, step);
        assert!(
            came.starts_with("no") && came.contains("code: 5,"),
            "step: {step}: {came}"
        );
    }
    let net = came_of(&said, "net");
    assert!(net.starts_with("no"), "step: net: {net}");
    let online = f.said("online");
    let net = came_of(&online, "net");
    assert!(
        net.starts_with("yes"),
        "step: net with the permission: {net}"
    );
    for name in ["held", "online"] {
        let p = f.plugin(name);
        assert_eq!(p["sandbox"], "full", "{name}: {}", f.state());
        assert_eq!(p["connected"], true, "{name}: {}", f.state());
        let own = list(&f.folder(name));
        assert!(own.contains(&sid(&f.data(name))), "{name}: {own}");
    }

    // Off the list, all of it ends, and it has nothing any more.
    let pids: Vec<&str> = came_of(&said, "child").split(' ').skip(1).collect();
    assert_eq!(pids.len(), 2, "{said}");
    for pid in &pids {
        assert!(runs(pid), "step: {pid} is there: {}", f.state());
    }
    let config = f.env.paths().config_file();
    write(
        &config,
        &read(&config).replace(r#"["held","online"]"#, r#"["online"]"#),
    );
    let out = f.env.run(&["msg", "config.reload"]);
    assert!(out.status.success(), "step: the new list: {out:?}");
    f.until("the plugin's end", || {
        pids.iter().all(|p| !runs(p)).then_some(())
    });
    f.until("its grants to be taken back", || {
        (!f.record("held").exists()).then_some(())
    });
    let own = list(&f.folder("held"));
    assert!(!own.contains(&sid(&f.data("held"))), "still there: {own}");
    let p = f.plugin("online");
    assert_eq!(p["connected"], true, "the other goes on: {}", f.state());
    assert!(f.record("online").exists(), "{}", f.state());

    let out = f.env.run(&["kill-server"]);
    assert!(out.status.success(), "{out:?}");
    let out = f.env.run(&["sandbox", "reset"]);
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(text.contains("took back"), "step: the reset: {out:?}");
    assert!(!f.record("online").exists(), "step: the reset: {out:?}");
    let own = list(&f.folder("online"));
    assert!(!own.contains(&sid(&f.data("online"))), "still there: {own}");
}

/// Where there can be no container it runs as before there was one, says so,
/// and still ends with all that it started.
#[test]
fn a_plugin_that_cannot_be_held_runs_and_says_so() {
    let f = Fixture::new(&["bare"], vec![("USERPROFILE", PathBuf::new())]);
    let secret = f.env.path().join("secret.txt");
    write(&secret, "s3cret");
    let asks = [
        "gate gate".to_owned(),
        "child child".into(),
        format!("secret read {}", secret.display()),
    ];
    f.install_probe("bare", "", &asks);
    f.start();
    let said = f.said("bare");
    for step in ["gate", "child", "secret"] {
        let came = came_of(&said, step);
        assert!(
            came.starts_with("yes"),
            "step: {step}: {came}\n{}",
            f.state()
        );
    }
    let p = f.plugin("bare");
    assert_eq!(p["sandbox"], "none", "{}", f.state());
    let why = "does not hold: USERPROFILE is not set";
    f.until("the reason in the log", || {
        f.log().contains(why).then_some(())
    });
    let pids: Vec<&str> = came_of(&said, "child").split(' ').skip(1).collect();
    let out = f.env.run(&["kill-server"]);
    assert!(out.status.success(), "{out:?}");
    f.until("the plugin's end", || {
        pids.iter().all(|p| !runs(p)).then_some(())
    });
}

/// Whether `program` is there and starts.
fn has(program: &str) -> bool {
    let out = Command::new(program).arg("--version").output();
    println!("{program}: {out:?}");
    let works = out.is_ok_and(|o| o.status.success());
    if !works {
        eprintln!("skipped: no {program} here");
    }
    works
}

/// Two at once, which change the list of one folder; and only the first start
/// has to.
#[test]
fn python_plugins_work_in_containers() {
    let names = ["one", "two"];
    let f = Fixture::new(&names, Vec::new());
    if !usable(&f.env) || !has("python") {
        return;
    }
    let script = include_str!("../../termos-shell/tests/fixtures/hello_plugin.py");
    let more = "status = true\ncommands = true\nnotify = true";
    for name in names {
        f.install(name, &["python", "hello_plugin.py"], more);
        write(&f.folder(name).join("hello_plugin.py"), script);
    }
    let both_there = |step: &str| {
        for name in names {
            let p = f.until(&format!("{step}: {name}"), || {
                let p = f.plugin(name);
                let shows = p["windows"].as_array().is_some_and(|w| w.len() == 1);
                (shows && p["sandbox"].is_string()).then_some(p)
            });
            if p["sandbox"] == "none" && f.log().contains("the Microsoft Store's") {
                eprintln!("skipped: only the Store's Python here");
                return false;
            }
            assert_eq!(p["sandbox"], "full", "step: {step}: {name}: {}", f.state());
        }
        true
    };
    f.start();
    if !both_there("the first start") {
        return;
    }
    // A server that has ended has written all of its log.
    let stop = || {
        let out = f.env.run(&["kill-server"]);
        assert!(out.status.success(), "{out:?}");
        f.until("the server's end", || (!f.env.server_alive()).then_some(()));
        f.log().matches("termos sandbox: opens").count()
    };
    let first = stop();
    println!("opened {first} folders:\n{}", read(&f.record("one")));
    f.start();
    both_there("the second start");
    assert_eq!(stop(), first, "opened again: {}", f.state());

    // Python's folder is as it was.
    let records = names.map(|n| read(&f.record(n)));
    let out = f.env.run(&["sandbox", "reset"]);
    assert!(out.status.success(), "step: the reset: {out:?}");
    for (name, record) in names.iter().zip(&records) {
        for folder in record.lines().filter_map(|l| l.strip_prefix("r\t")) {
            let after = list(Path::new(folder));
            assert!(!after.contains(&sid(&f.data(name))), "{folder}: {after}");
        }
    }
}

#[test]
fn a_node_plugin_works_in_a_container() {
    let f = Fixture::new(&["js"], Vec::new());
    if !usable(&f.env) || !has("node") {
        return;
    }
    f.install("js", &["node", "plugin.js"], "");
    let script = r#"
const say = require('./say.js');
const s = require('net').connect(process.env.TERMOS_SOCKET, () => {
  s.write(say({ version: VERSION, kind: 'plugin', token: process.env.TERMOS_PLUGIN_TOKEN }));
});
s.on('data', () => {});
s.on('error', e => { console.error(String(e)); process.exit(1); });
"#;
    let script = script.replace("VERSION", &termos_core::wire::RPC_VERSION.to_string());
    write(&f.folder("js").join("plugin.js"), &script);
    write(
        &f.folder("js").join("say.js"),
        "module.exports = params => JSON.stringify({ jsonrpc: '2.0', id: 0, method: 'hello', params }) + '\\n';\n",
    );
    f.start();
    f.until("node's hello", || {
        (f.plugin("js")["connected"] == true).then_some(())
    });
    assert_eq!(f.plugin("js")["sandbox"], "full", "{}", f.state());
}

/// `~/.cargo` is on the `PATH`, and the key for crates.io is in it.
#[test]
fn agents_commands_do_not_read_cargos_key() {
    let f = Fixture::new(&[], Vec::new());
    if !usable(&f.env) {
        return;
    }
    let home = f.env.path().to_owned();
    let cargo = home.join(".cargo");
    let (key, config) = (cargo.join("credentials.toml"), cargo.join("config.toml"));
    let tool = cargo.join("bin").join("tool.txt");
    write(&key, "s3cret");
    write(&config, "the config");
    write(&tool, "the tool");
    let project = home.join("proj");
    std::fs::create_dir(&project).expect("mkdir");
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    let path = format!(
        r"{}\bin;{root}\System32;{root};{root}\System32\WindowsPowerShell\v1.0",
        cargo.display()
    );
    let reads = |file: &Path| {
        let line = format!("[IO.File]::ReadAllText('{}')", file.display());
        let all = [
            "sandbox",
            "run",
            "--",
            "powershell.exe",
            "-NoProfile",
            "-Command",
            &line,
        ];
        let mut c = f.env.command_in(&project, &all);
        let out = c.env("PATH", &path).env("USERPROFILE", &home).output();
        let out = out.expect("termos");
        println!("{}: {out:?}", file.display());
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    let grants = || read(&f.env.paths().state_dir.join("sandbox").join("grants"));
    for step in ["at first", "with a new key"] {
        assert_eq!(reads(&config), "the config", "step: {step}\n{}", grants());
        assert_eq!(reads(&tool), "the tool", "step: {step}\n{}", grants());
        assert_eq!(
            reads(&key),
            "",
            "step: {step}\n{}\n{}",
            grants(),
            list(&key)
        );
        // Saved as many programs do.
        let mut new = std::fs::File::create(cargo.join("new.tmp")).expect("create");
        new.write_all(b"s3cret too").expect("write");
        drop(new);
        std::fs::rename(cargo.join("new.tmp"), &key).expect("rename");
    }
}
