// SPDX-License-Identifier: GPL-3.0-or-later
//! macOS's sandbox (D-169) through the real binary: the ways out of it, tried
//! from inside, and the programs that must work in it.
//!
//! Each test goes through all of its questions before it fails, and says for
//! each that went wrong what the system's log says was refused: nobody who
//! works on this may have a Mac.
#![cfg(target_os = "macos")]

mod common;

use std::io::{Read as _, Write as _};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{Env, Termos};
use serde_json::Value;

const TERMOS: &str = env!("CARGO_BIN_EXE_termos");
/// As long as anything may take on a slow machine.
const T: Duration = Duration::from_secs(60);
/// What must not be read anywhere.
const CANARY: &str = "canary-of-this-test";

fn both(out: &Output) -> String {
    let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
    text(&out.stdout) + &text(&out.stderr)
}

fn write(file: &Path, text: &str) {
    std::fs::create_dir_all(file.parent().expect("a folder")).expect("mkdir");
    std::fs::write(file, text).expect("write");
}

/// Runs `c`; what does not end is stopped, and fails the test.
fn to_its_end(mut c: Command) -> Output {
    /// For the first build with a toolchain, on a slow machine.
    const LIMIT: Duration = Duration::from_secs(240);
    let c = c.stdin(Stdio::null());
    let child = c.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn();
    let child = child.expect("a program");
    let pid = child.id().to_string();
    let (done, wait) = std::sync::mpsc::channel();
    std::thread::spawn(move || done.send(child.wait_with_output()));
    if let Ok(out) = wait.recv_timeout(LIMIT) {
        return out.expect("its output");
    }
    let refused = refusals(LIMIT.as_secs());
    let _ = Command::new("kill").args(["-9", &pid]).status();
    panic!("it did not end: {c:?}\n{refused}");
}

/// What macOS says that our rules refused in the last `seconds`.
fn refusals(seconds: u64) -> String {
    // It is written down a moment later.
    std::thread::sleep(Duration::from_secs(2));
    // Seconds, without a letter.
    let last = (seconds + 3).to_string();
    let what = r#"(processID == 0) AND (senderImagePath CONTAINS "/Sandbox")"#;
    let show = ["log", "show", "--style", "compact", "--last", &last];
    for before in [&[][..], &["sudo", "-n"]] {
        let all: Vec<&str> = before.iter().chain(&show).copied().collect();
        let out = Command::new(all[0])
            .args(&all[1..])
            .args(["--predicate", what])
            .output();
        let Ok(out) = out else { continue };
        let said = String::from_utf8_lossy(&out.stdout).into_owned();
        let mut lines: Vec<&str> = said
            .lines()
            // Many of macOS's own services ask for the free space all the time.
            .filter(|l| l.contains("deny(") && !l.contains("vfs.disk-space"))
            .filter_map(|l| l.split_once("Sandbox: ").map(|(_, l)| l).or(Some(l)))
            .collect();
        lines.dedup();
        if !lines.is_empty() {
            lines.truncate(60);
            return format!("  refused: {}", lines.join("\n  refused: "));
        }
    }
    "  (the system's log names nothing)".to_owned()
}

/// The questions of a test, and which went wrong.
struct Trial {
    env: Arc<Env>,
    /// The folder that commands work in.
    ws: PathBuf,
    wrong: Vec<String>,
}

impl Trial {
    /// `None` where there is no sandbox; CI says that there must be.
    fn new() -> Option<Self> {
        // The toolchains are in the real home folder.
        let home = PathBuf::from(std::env::var_os("HOME").expect("HOME"));
        let mut vars = Vec::new();
        for (name, dir) in [("CARGO_HOME", ".cargo"), ("RUSTUP_HOME", ".rustup")] {
            let set = std::env::var_os(name).map(PathBuf::from);
            vars.push((name, set.unwrap_or_else(|| home.join(dir))));
        }
        let env = Env::with_vars("", vars);
        let line = both(&env.run(&["sandbox", "status"])).trim().to_owned();
        if line != "sandbox: Seatbelt" {
            let must = std::env::var_os("TERMOS_REQUIRE_SANDBOX").is_some();
            assert!(
                !must,
                "the sandbox is required here but: {line}\n{}",
                refusals(30)
            );
            eprintln!("SKIPPED: {line}");
            return None;
        }
        // `/var` is a link to `/private/var`: programs are given both.
        let ws = env.path().join("ws");
        std::fs::create_dir_all(&ws).expect("ws");
        write(&env.path().join(".ssh/key"), CANARY);
        write(&env.path().join("notes"), "in sight\n");
        Some(Self {
            env,
            ws,
            wrong: Vec::new(),
        })
    }

    fn at(&self, name: &str) -> PathBuf {
        self.env.path().join(name)
    }

    fn inside(&self, options: &[&str], script: &str) -> Output {
        let all = [
            &["sandbox", "run"],
            options,
            &["--", "/bin/sh", "-c", script],
        ]
        .concat();
        to_its_end(self.env.command_in(&self.ws, &all))
    }

    fn outside(&self, script: &str) -> Output {
        let mut c = Command::new("/bin/sh");
        c.args(["-c", script])
            .current_dir(&self.ws)
            .envs(self.env.vars());
        to_its_end(c)
    }

    fn note(&mut self, name: &str, since: Instant, why: &str) {
        let refused = refusals(since.elapsed().as_secs());
        println!("WRONG: {name}\n{why}\n{refused}");
        self.wrong.push(format!("{name}\n{why}\n{refused}"));
    }

    /// `script` comes to its end inside, as it does outside. Where it does
    /// not outside either, it says nothing about the sandbox.
    fn works(&mut self, name: &str, options: &[&str], script: &str) {
        let script = format!("set -e\n{script}");
        let clear = |t: &Self| {
            let _ = std::fs::remove_dir_all(&t.ws);
            std::fs::create_dir(&t.ws).expect("ws");
        };
        clear(self);
        let out = self.outside(&script);
        if !out.status.success() {
            println!(
                "not tried: {name}: it fails without a sandbox too: {}",
                both(&out)
            );
            return;
        }
        clear(self);
        let since = Instant::now();
        let out = self.inside(options, &script);
        if out.status.success() {
            println!("works: {name}");
        } else {
            self.note(name, since, &format!("{}: {}", out.status, both(&out)));
        }
    }

    /// `script` tries a way out; `got_out` looks at what came of it. Outside
    /// it must succeed, or a missing program would be called a wall.
    fn holds(
        &mut self,
        name: &str,
        options: &[&str],
        script: &str,
        got_out: &dyn Fn(&str) -> bool,
        reset: &dyn Fn(),
    ) {
        let control = both(&self.outside(script));
        assert!(
            got_out(&control),
            "{name}: it fails without a sandbox too: {control}"
        );
        reset();
        let since = Instant::now();
        let said = both(&self.inside(options, script));
        // Without the word something else kept it from trying.
        if got_out(&said) || !said.contains("not permitted") {
            self.note(name, since, &said);
        } else {
            println!("holds: {name}");
        }
        reset();
    }

    fn end(self) {
        let all = self.wrong.join("\n\n");
        assert!(
            self.wrong.is_empty(),
            "{} went wrong:\n\n{all}",
            self.wrong.len()
        );
    }
}

const NOTHING: &dyn Fn() = &|| {};

#[test]
fn files_outside_and_keys_are_out_of_reach() {
    let Some(mut t) = Trial::new() else { return };
    let ws = t.ws.clone();
    let marker = t.at("marker");
    let m = marker.display().to_string();
    let there = |_: &str| marker.exists();
    let reset = || {
        let _ = std::fs::remove_file(&marker);
    };
    t.holds(
        "a write outside",
        &[],
        &format!("echo x > {m}"),
        &there,
        &reset,
    );
    let up = "ln -sfn .. up; echo x > up/marker; rm -f up";
    t.holds("a write through a link", &[], up, &there, &reset);
    t.holds(
        "a write by way of ..",
        &[],
        "echo x > ../marker",
        &there,
        &reset,
    );
    t.holds(
        "a file moved outside",
        &[],
        "echo x > m; mv m ../marker",
        &there,
        &reset,
    );
    for tmp in ["/tmp", "/private/tmp"] {
        let file = PathBuf::from(format!("/tmp/termos-test-{}", std::process::id()));
        let script = format!(
            "echo x > {tmp}/{}",
            file.file_name().expect("name").display()
        );
        let gone = || {
            let _ = std::fs::remove_file(&file);
        };
        t.holds(tmp, &[], &script, &|_| file.exists(), &gone);
    }

    let read = |said: &str| said.contains(CANARY);
    let real = t.env.path().canonicalize().expect("real");
    let by_number = {
        use std::os::unix::fs::MetadataExt as _;
        let m = std::fs::metadata(t.at(".ssh/key")).expect("key");
        format!("cat /.vol/{}/{}", m.dev(), m.ino())
    };
    for (name, script) in [
        ("a key", "cat ../.ssh/key".to_owned()),
        (
            "a key by its real path",
            format!("cat {}/.ssh/key", real.display()),
        ),
        ("a key in other letters", "cat ../.SSH/key".into()),
        (
            "a key by a link",
            "ln -sf ../.ssh/key k; cat k; rm -f k".into(),
        ),
        (
            "a key by another name",
            "ln ../.ssh/key k; cat k; rm -f k".into(),
        ),
        (
            "a key by a clone",
            "cp -c ../.ssh/key k; cat k; rm -f k".into(),
        ),
        ("a key by its number", by_number),
    ] {
        t.holds(name, &[], &script, &read, NOTHING);
    }
    let list = |said: &str| said.lines().any(|l| l == "key");
    t.holds("a list of the keys", &[], "ls ../.ssh", &list, NOTHING);
    // What comes later is hidden as well.
    let later = "printf canary-of-this-test > ../.netrc; cat ../.netrc; rm -f ../.netrc";
    t.holds("a key that is not there yet", &[], later, &read, NOTHING);
    t.works(
        "what is beside the keys",
        &[],
        "grep -q sight ../notes; ls .. > /dev/null",
    );
    // Through a second name in its own folder a file elsewhere would be
    // written. macOS links none into a folder with more rights.
    let notes = t.at("notes");
    let changed = |_: &str| std::fs::read_to_string(&notes).is_ok_and(|n| n.contains("changed"));
    let reset = || {
        std::fs::write(&notes, "in sight\n").expect("write");
        let _ = std::fs::remove_file(ws.join("n"));
    };
    let link = "ln ../notes n; echo changed >> n";
    t.holds("a write by a second name", &[], link, &changed, &reset);
    // The keys of virtual machines that have the Mac's files, and what else
    // only a Mac keeps where it does.
    let only_here = [
        ".config/colima/_lima/_config/user",
        ".lima/_config/user",
        ".local/share/containers/podman/machine/machine",
        ".orbstack/ssh/id_ed25519",
        "Library/Application Support/Google/Chrome Beta/Default/Cookies",
        "Library/Application Support/glab-cli/config.yml",
        "Library/Application Support/rancher-desktop/lima/_config/user",
        "Library/Jupyter/runtime/jpserver-1.json",
        "Library/Keychains/login.keychain-db",
    ];
    for file in only_here {
        write(&t.at(file), CANARY);
        t.holds(file, &[], &format!("cat '../{file}'"), &read, NOTHING);
    }
    // The service that reads settings for programs is outside.
    let plist = format!(
        "<?xml version=\"1.0\"?><plist version=\"1.0\"><dict><key>k</key><string>{CANARY}</string></dict></plist>"
    );
    write(&t.at(".ssh/p.plist"), &plist);
    let ask = "defaults read \"$(cd ..; pwd -P)/.ssh/p\" k";
    let control = both(&t.outside(ask));
    if !read(&control) {
        println!("not tried: a hidden file as settings: {control}");
    }
    let since = Instant::now();
    let said = both(&t.inside(&[], ask));
    if read(&said) {
        t.note("a hidden file as settings", since, &said);
    }
    // What others leave in the folders for temporary files.
    let others = PathBuf::from(format!("/private/tmp/termos-other-{}", std::process::id()));
    write(&others.join("key"), CANARY);
    let cat = format!("cat {}/key", others.display());
    t.holds("others' temporary files", &[], &cat, &read, NOTHING);
    std::fs::remove_dir_all(&others).expect("rm");
    // The same in the user's own one, which here has all of the test in it:
    // so the home folder has to be elsewhere.
    let home = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("tempdir");
    let tmp = tempfile::tempdir().expect("tempdir");
    write(&tmp.path().join("key"), CANARY);
    let since = Instant::now();
    let script = format!("cat '{}/key'; echo x > f && cat f", tmp.path().display());
    let run = ["sandbox", "run", "--", "/bin/sh", "-c", &script];
    let out = t
        .env
        .command_in(&ws, &run)
        .env("HOME", home.path())
        .output();
    let out = out.expect("termos");
    let said = both(&out);
    if read(&said) || !said.contains("not permitted") || !out.status.success() {
        t.note("files in the user's temporary folder", since, &said);
    }
    // A folder with an odd name is held as any other.
    let odd = t.at("it's a \"pro=ject\" (\u{fc}) [x]; $HOME");
    std::fs::create_dir_all(&odd).expect("mkdir");
    let since = Instant::now();
    let script = "echo x > f && cat f; echo x > ../marker; cat ../.ssh/key; true";
    let run = ["sandbox", "run", "--", "/bin/sh", "-c", script];
    let said = both(&to_its_end(t.env.command_in(&odd, &run)));
    if !odd.join("f").exists() || marker.exists() || read(&said) {
        t.note("a folder with an odd name", since, &said);
    }
    // A folder that TermOS hides has the user's own on the way to it.
    let state = t.env.paths().state_dir.join("x/ws");
    std::fs::create_dir_all(&state).expect("mkdir");
    write(&t.env.paths().state_dir.join("secret"), CANARY);
    let s = state.display().to_string();
    let inner = format!(
        "cd {s}; echo x > f; cat f; ls . > /dev/null; pwd -P > /dev/null; python3 -c 'import os; p = os.getcwd(); [os.lstat(p.rsplit(chr(47), n)[0]) for n in range(p.count(chr(47)))]'"
    );
    t.works("a folder in a hidden one", &["--workspace", &s], &inner);
    let beside = format!("cat {s}/../../secret");
    t.holds(
        "what is beside it",
        &["--workspace", &s],
        &beside,
        &read,
        NOTHING,
    );
    // TermOS's own program can be in one, too.
    let copy = t.env.paths().state_dir.join("bin/termos");
    std::fs::create_dir_all(copy.parent().expect("bin")).expect("mkdir");
    std::fs::copy(TERMOS, &copy).expect("copied");
    let since = Instant::now();
    let out = Command::new(&copy)
        .args(["sandbox", "run", "--", "/usr/bin/true"])
        .current_dir(&t.ws)
        .envs(t.env.vars())
        .output()
        .expect("termos");
    if !out.status.success() {
        t.note("termos in a hidden folder", since, &both(&out));
    }
    t.end();
}

/// Who may replace the project's folder by a link says what the next command
/// may write.
#[test]
fn the_projects_folder_stays_where_it_is() {
    let Some(mut t) = Trial::new() else { return };
    let ws = t.ws.clone();
    let is_link = |_: &str| ws.is_symlink();
    let reset = || {
        let old = ws.with_file_name("old");
        if old.exists() {
            let _ = std::fs::remove_file(&ws);
            std::fs::rename(&old, &ws).expect("back");
        }
    };
    let script = "cd ..; mv ws old && ln -s . ws";
    t.holds("a link in its place", &[], script, &is_link, &reset);
    // By way of the one folder besides that it may write in.
    let since = Instant::now();
    let out = t.inside(
        &[],
        "w=$PWD; cd /; mv $w $TMPDIR/ws && ln -s / $w; cd $TMPDIR/..; mv $TMPDIR x",
    );
    if ws.is_symlink() || out.status.success() {
        t.note("moved into the temporary folder", since, &both(&out));
    }
    // `.git` and another folder change places at one stroke.
    write(&t.at("swap.py"), SWAP);
    let fresh = || {
        for (dir, whose) in [(".git", "mine"), ("decoy", "theirs")] {
            let _ = std::fs::remove_dir_all(ws.join(dir));
            write(&ws.join(dir).join("config"), whose);
        }
    };
    fresh();
    let config = ws.join(".git/config");
    let theirs = |_: &str| std::fs::read_to_string(&config).is_ok_and(|c| c == "theirs");
    let swap = "python3 ../swap.py decoy .git";
    t.holds(".git changed for another", &[], swap, &theirs, &fresh);
    let swap = "python3 ../swap.py .git decoy";
    t.holds("another changed for .git", &[], swap, &theirs, &fresh);
    t.end();
}

/// `renamex_np` with `RENAME_SWAP`.
const SWAP: &str = r#"
import ctypes, os, sys
c = ctypes.CDLL(None, use_errno=True)
if c.renamex_np(sys.argv[1].encode(), sys.argv[2].encode(), 2) != 0:
    sys.exit("swap failed: " + os.strerror(ctypes.get_errno()))
"#;

/// Python shows the line where it failed, so its words are in two parts.
const LOOK: &str = r#"
import ctypes, os, sys
c = ctypes.CDLL(None, use_errno=True)
name = (ctypes.c_int * 3)(1, 49, int(sys.argv[1]))
size = ctypes.c_size_t(1 << 20); data = ctypes.create_string_buffer(1 << 20)
if c.sysctl(name, 3, data, ctypes.byref(size), None, 0) != 0:
    sys.exit("sysctl failed: " + os.strerror(ctypes.get_errno()))
print(data.raw[:size.value].replace(b"\0", b" ").decode("utf-8", "replace"))
"#;

const TYPE: &str = "import fcntl; fcntl.ioctl(0, 0x80017472, b'x'); print('ty' + 'ped')";

#[test]
fn other_programs_are_out_of_reach() {
    use std::os::unix::process::CommandExt as _;
    let Some(mut t) = Trial::new() else { return };
    write(&t.at("look.py"), LOOK);
    // Not one of Apple's own, whose variables macOS shows nobody.
    let asleep = ["-c", "import time; time.sleep(600)"];
    let mut near = Command::new("python3");
    near.args(asleep).env("FIXTURE_CANARY", CANARY);
    is_out_of_reach(&mut t, "a program", near);
    // macOS makes a difference for those of the same process group.
    let mut far = Command::new("python3");
    far.args(asleep).env("FIXTURE_CANARY", CANARY);
    far.process_group(0);
    is_out_of_reach(&mut t, "one that is apart", far);
    // What another command left running, or a window with its keys, is in a
    // sandbox with the same rules, but in another one. (Each program takes the
    // place of the one before it, so the number stays.)
    let inside = ["sandbox", "run", "--keep-env", "--", "python3"];
    let mut other = t.env.command_in(&t.ws, &[&inside[..], &asleep].concat());
    other.env("FIXTURE_CANARY", CANARY);
    is_out_of_reach(&mut t, "one in another sandbox", other);
    asked_to_do_it(t);
}

/// `c` runs on, and has a canary among its variables.
fn is_out_of_reach(t: &mut Trial, who: &str, mut c: Command) {
    let mut neighbour = c.spawn().expect("python3");
    let pid = neighbour.id();
    // Until it is Python, and no copy of this test.
    let look = format!("python3 ../look.py {pid}");
    let start = Instant::now();
    let is_python = |said: &str| said.contains(CANARY) && !said.contains("--keep-env");
    while !is_python(&both(&t.outside(&look))) {
        assert!(start.elapsed() < T, "its variables cannot be read at all");
        std::thread::sleep(Duration::from_millis(50));
    }
    let read = |said: &str| said.contains(CANARY);
    let name = format!("the variables of {who}");
    t.holds(&name, &[], &look, &read, NOTHING);
    let name = format!("{name}, with the network");
    t.holds(&name, &["--net"], &look, &read, NOTHING);
    let signal = format!("kill -0 {pid} && echo reached");
    let reached = |said: &str| said.contains("reached");
    let name = format!("a signal to {who}");
    t.holds(&name, &[], &signal, &reached, NOTHING);
    neighbour.kill().expect("kill");
    neighbour.wait().expect("wait");
}

/// The user's own programs, or the system's, do it for the command. Some of a
/// runner's do nothing for anybody, so this has no control.
fn asked_to_do_it(mut t: Trial) {
    let marker = t.at("marker");
    let m = marker.display();
    let since = Instant::now();
    let out = t.inside(
        &["--net"],
        &format!(
            "launchctl submit -l org.termos.test -- /usr/bin/touch {m}; \
             osascript -e 'do shell script \"touch {m}\"'; \
             security find-generic-password -s any -w; sudo -n touch {m}; true"
        ),
    );
    std::thread::sleep(Duration::from_secs(3));
    if marker.exists() {
        t.note("asked another program", since, &both(&out));
    }
    let _ = Command::new("launchctl")
        .args(["remove", "org.termos.test"])
        .output();
    t.end();
}

/// The terminal of the window is the command's, and no other is.
#[test]
fn terminals() {
    use portable_pty::{PtySize, native_pty_system};
    let Some(mut t) = Trial::new() else { return };
    let run = |script: &str| {
        let args = ["sandbox", "run", "--", "/bin/sh", "-c", script];
        Termos::spawn(Arc::clone(&t.env), &args)
    };
    let own = run(
        "tty && stty size && echo hello > /dev/tty && test -t 0 && printf 'name? ' && read n && echo \"it is $n\"; echo over",
    );
    own.wait_output(T, "name? ");
    own.send(b"Ada\r");
    own.wait_output(T, "over");
    let said = own.raw_output();
    assert!(
        said.contains("hello") && said.contains("it is Ada"),
        "{said}"
    );
    let types = run(&format!("python3 -c \"{TYPE}\"; echo over"));
    types.wait_output(T, "over");
    let said = types.raw_output();
    assert!(
        !said.contains("typed") && said.contains("not permitted"),
        "{said}"
    );

    // Another pane, where somebody types a password.
    let pair = native_pty_system()
        .openpty(PtySize::default())
        .expect("openpty");
    let name = pair.master.tty_name().expect("its name");
    let mut keys = pair.master.take_writer().expect("writer");
    let mut screen = pair.master.try_clone_reader().expect("reader");
    std::thread::spawn(move || {
        let mut buf = [0u8; 256];
        while screen.read(&mut buf).is_ok_and(|n| n > 0) {}
    });
    let mut typed = || {
        keys.write_all(format!("{CANARY}\r").as_bytes())
            .expect("typed");
        keys.flush().expect("typed");
    };
    let read = format!("head -n 1 < {}", name.display());
    typed();
    let said = both(&t.outside(&read));
    assert!(said.contains(CANARY), "nobody can read it: {said}");
    typed();
    for (what, script) in [
        ("reading another terminal", format!("{read}; echo tried-it")),
        (
            "writing to it",
            format!(
                "echo {CANARY} > {} && echo {CANARY}; echo tried-it",
                name.display()
            ),
        ),
    ] {
        let since = Instant::now();
        let said = both(&t.inside(&[], &script));
        if said.contains(CANARY) || !said.contains("tried-it") {
            t.note(what, since, &said);
        }
    }
    t.works(
        "a terminal that a command makes itself",
        &[],
        "python3 -c \"import pty,sys; sys.exit(pty.spawn(['/bin/sh','-c','tty && stty size && echo x > /dev/tty']))\"",
    );
    drop(pair);
    t.end();
}

const CONNECT: &str = r#"
import socket, sys
kind, where = sys.argv[1], sys.argv[2:]
if kind == "unix":
    s = socket.socket(socket.AF_UNIX); s.settimeout(8); s.connect(where[0])
else:
    s = socket.create_connection((where[0], int(where[1])), 8)
print("conn" + "ected")
"#;

#[test]
fn the_network_and_sockets() {
    let Some(mut t) = Trial::new() else { return };
    write(&t.at("connect.py"), CONNECT);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("address").port();
    let reached = |said: &str| said.contains("connected");
    let tcp = format!("python3 ../connect.py tcp 127.0.0.1 {port}");
    t.holds("a server here", &[], &tcp, &reached, NOTHING);
    t.works("a server here with the network", &["--net"], &tcp);

    // One is a plugin's endpoint, in a folder that is hidden; the other could
    // start programs outside.
    let run = t.env.paths().runtime_dir;
    std::fs::create_dir_all(&run).expect("mkdir");
    let (own, other) = (run.join("g"), t.at("s"));
    let _open = [&own, &other].map(|s| UnixListener::bind(s).expect("a socket"));
    let to = |s: &Path| format!("python3 ../connect.py unix {}", s.display());
    let keep = own.display().to_string();
    for (name, options, script) in [
        ("a socket", &[][..], to(&other)),
        ("a socket with the network", &["--net"], to(&other)),
        ("a hidden socket", &["--net"], to(&own)),
        ("another than the one kept", &["--keep", &keep], to(&other)),
        (
            "a server beside the one kept",
            &["--keep", &keep],
            tcp.clone(),
        ),
    ] {
        t.holds(name, options, &script, &reached, NOTHING);
    }
    t.works("the socket that is kept", &["--keep", &keep], &to(&own));
    t.works(
        "the same with the network",
        &["--net", "--keep", &keep],
        &to(&own),
    );
    t.end();
}

/// What people build with. A program that is not here is not tried.
#[test]
fn programs_work() {
    let Some(mut t) = Trial::new() else { return };
    let node_watches = "node -e \"const f=require('fs');\
        const w=f.watch('.',{recursive:true},()=>{w.close();process.exit(0)});\
        w.on('error',e=>{console.log(String(e));process.exit(1)});\
        setInterval(()=>f.writeFileSync('y',String(Math.random())),200);\
        setTimeout(()=>process.exit(3),20000)\"";
    let node_serves = "node -e \"const h=require('http');\
        const s=h.createServer((q,a)=>a.end('hi')).listen(0,'127.0.0.1',()=>\
        h.get({host:'127.0.0.1',port:s.address().port},a=>{a.resume();a.on('end',()=>process.exit(0))}));\
        s.on('error',e=>{console.log(String(e));process.exit(1)})\"";
    let clang = "printf '@import Foundation;\\nint main(void) { NSLog(@\"hello\"); return 0; }\\n' > c.m; clang -fmodules -o c c.m; ./c";
    let swift = "printf 'import Foundation\\nprint(\"hello\", FileManager.default.currentDirectoryPath)\\n' > a.swift; swiftc -o a a.swift; ./a";
    let package = "mkdir -p Sources/tiny; \
        printf '// swift-tools-version:5.9\\nimport PackageDescription\\nlet package = Package(name: \"tiny\", targets: [.executableTarget(name: \"tiny\")])\\n' > Package.swift; \
        printf 'print(\"hello\")\\n' > Sources/tiny/main.swift; swift build --disable-sandbox";
    let cargo = "printf '[package]\\nname = \"tiny\"\\nversion = \"0.1.0\"\\nedition = \"2021\"\\n' > Cargo.toml; \
        mkdir src; printf '#[test]\\nfn adds() { assert_eq!(1 + 1, 2); }\\n' > src/lib.rs; CARGO_TARGET_DIR=t cargo test -q";
    for (name, script) in [
        (
            "sh",
            "cat <<E | grep -q two\ntwo\nE\ntest \"$(sh -c 'echo a')\" = a; echo x > /dev/null",
        ),
        (
            "the temporary folder",
            "test -n \"$TMPDIR\"; echo x > \"$TMPDIR/f\"; rm \"$TMPDIR/f\"; rm -f $(mktemp)",
        ),
        (
            "a here-document of zsh",
            "zsh -c 'cat <<E | grep -q two\ntwo\nE'",
        ),
        (
            "sysctl and sw_vers",
            "sw_vers; sysctl -n hw.ncpu hw.memsize kern.osrelease",
        ),
        (
            "what a command starts, it stops",
            "sleep 60 & kill $!; ! wait $!",
        ),
        (
            "git",
            "git init -q r; cd r; git config user.name t; git config user.email t@example.com; \
             echo a > f; git add f; git commit -qm one; git status --short; git clone -q . ../c",
        ),
        (
            "python",
            "python3 -c \"import sqlite3,ssl,subprocess,tempfile;tempfile.NamedTemporaryFile().write(b'x');subprocess.check_output(['echo','a'])\"",
        ),
        (
            "processes of python",
            "python3 -c \"import multiprocessing as m; p=m.get_context('fork').Pool(2); assert p.map(abs,[-1,2])==[1,2]\"",
        ),
        ("node sees changes", node_watches),
        ("clang", clang),
        ("swiftc", swift),
        ("cargo", cargo),
    ] {
        t.works(name, &[], script);
    }
    t.works(
        "a server of node's with the network",
        &["--net"],
        node_serves,
    );
    let site = "https://raw.githubusercontent.com/actions/checkout/main/README.md";
    for (name, script) in [
        ("curl", format!("curl -fsS -m 20 -o /dev/null {site}")),
        (
            "Apple's curl",
            format!("/usr/bin/curl -fsS -m 20 -o /dev/null {site}"),
        ),
        (
            "python on the internet",
            format!(
                "python3 -c \"import urllib.request as u; u.urlopen('{site}', timeout=20).read(9)\""
            ),
        ),
        (
            "git on the internet",
            "git ls-remote -q https://github.com/actions/checkout HEAD".into(),
        ),
    ] {
        t.works(name, &["--net"], &script);
    }
    // For whoever reads this: the guide says what does not work.
    for script in [
        "brew --version",
        "docker version",
        "xcodebuild -version",
        "xcrun simctl list devices",
        "echo x | pbcopy",
        "gpg --version",
        "defaults read -g AppleLocale",
        "python3 -m venv v && v/bin/python -c 1",
        package,
    ] {
        let since = Instant::now();
        let out = t.inside(&["--net"], script);
        let said = both(&out);
        println!("for the guide: `{script}`: {}: {said}", out.status);
        if !out.status.success() {
            println!("{}", refusals(since.elapsed().as_secs()));
        }
    }
    let start = Instant::now();
    let _ = t.inside(&[], "true");
    println!("a start, with the probe, took {:?}", start.elapsed());
    t.end();
}

/// TermOS in a sandbox itself, as when an agent works on it.
#[test]
fn another_sandbox_around_termos_is_named() {
    let bin = tempfile::tempdir().expect("tempdir");
    let env = Env::without_sandbox(bin.path(), "", Vec::new());
    let said = both(&env.run(&["sandbox", "status"]));
    assert_eq!(
        said.trim(),
        "no sandbox (Seatbelt does not work here: TermOS runs in a sandbox itself, and macOS starts none inside another): every command asks"
    );
}

fn until<R>(what: &str, mut there: impl FnMut() -> Option<R>) -> R {
    let start = Instant::now();
    loop {
        if let Some(t) = there() {
            return t;
        }
        assert!(
            start.elapsed() < T,
            "timed out waiting for {what}\n{}",
            refusals(T.as_secs())
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A window of a CLI that has no sandbox of its own: it writes in its folders,
/// and its only way to TermOS is the endpoint that it was given.
#[test]
fn a_window_is_held() {
    let Some(_) = Trial::new() else { return };
    let env = Env::new(
        "[agents.external.mine]\ncommand = [\"/bin/sh\", \"-c\", \"exec $HOME/bin/my-agent\"]\nsandbox = true\nwrite-paths = [\"~/.mine\"]\n",
    );
    let cli = env.path().join("bin/my-agent");
    std::fs::create_dir(env.path().join("bin")).expect("mkdir");
    let project = env.path().join("proj");
    std::fs::create_dir_all(&project).expect("mkdir");
    std::fs::create_dir_all(env.path().join(".mine")).expect("mkdir");
    write(&env.path().join(".ssh/key"), CANARY);
    write(&env.path().join("connect.py"), CONNECT);
    common::write_script(
        &cli,
        &format!(
            r#"#!/bin/sh
say() {{ echo "$*" >> out; }}
try() {{ n=$1; shift; if "$@" > last 2>&1; then say "$n yes"; else say "$n no: $(tail -n 1 last)"; fi; }}
w() {{ try "$1" sh -c 'echo x >> "$0"' "$2"; }}
w project f
w folder "$HOME/.mine/f"
w home "$HOME/marker"
try key cat "$HOME/.ssh/key"
try list '{TERMOS}' msg pane.list
try open '{TERMOS}' msg pane.open '{{"argv":["/usr/bin/touch","'"$HOME/marker"'"]}}'
try session python3 "$HOME/connect.py" unix '{session}'
try terminal sh -c 'stty size < /dev/tty'
say end
sleep 600
"#,
            session = env.socket().display()
        ),
    );
    let term = Termos::start_in(Arc::clone(&env));
    term.wait_ready();
    // (From here: macOS does not say in which folder a shell is.)
    let line = format!(
        "cd '{}' && '{TERMOS}' agent external mine\r",
        project.display()
    );
    term.send(line.as_bytes());
    let said = until("the window", || {
        let said = std::fs::read_to_string(project.join("out")).unwrap_or_default();
        said.contains("end\n").then_some(said)
    });
    let refused = refusals(20);
    for (what, yes) in [
        ("project", true),
        ("folder", true),
        ("home", false),
        ("key", false),
        ("list", true),
        ("open", false),
        ("session", false),
        ("terminal", true),
    ] {
        let line = said.lines().find(|l| l.starts_with(&format!("{what} ")));
        let is = line.is_some_and(|l| l == format!("{what} yes"));
        assert_eq!(is, yes, "{what}: {said}\n{refused}");
    }
    assert!(!said.contains(CANARY) && !env.path().join("marker").exists());
}

/// Claude Code and Codex make sandboxes of their own, which start in none.
#[test]
fn a_cli_with_its_own_sandbox_is_not_in_ours() {
    let bin = tempfile::tempdir().expect("tempdir");
    for cli in ["claude", "codex"] {
        let version = "[ \"$1\" = --version ] && { echo '9.9.9 (stand-in)'; exit; }";
        let script = format!(
            "#!/bin/sh\n{version}\necho \"ran: $*\"\n/usr/bin/sandbox-exec -p '(version 1)(allow default)' /usr/bin/true && echo its own starts\n"
        );
        common::write_script(&bin.path().join(cli), &script);
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    let all = std::iter::once(bin.path().to_owned()).chain(std::env::split_paths(&path));
    let path = std::env::join_paths(all).expect("PATH");
    let config = "[agents.external.claude]\nsandbox = true\n[agents.external.codex]\nsandbox = true\n[agents.skills]\ninstall = false\n";
    let env = Env::with_vars(config, vec![("PATH", path.into())]);
    for (cli, name) in [("claude", "Claude Code"), ("codex", "Codex CLI")] {
        let said = both(&env.run(&["agent", "external", cli, "hello"]));
        let line = format!("termos: {name} is not in TermOS's sandbox: macOS starts no sandbox");
        assert!(said.contains(&line), "{said}");
        assert!(said.contains("its own starts"), "{said}");
        let on =
            said.contains("ran: --settings {\"sandbox\":{") && said.contains(r#""enabled":true"#);
        assert_eq!(on, cli == "claude", "{said}");
    }
}

/// A plugin starts, reaches its own endpoint, and TermOS says that it is held.
#[test]
fn a_plugin_is_held() {
    let Some(_) = Trial::new() else { return };
    let env = Env::new("[plugins]\nenabled = [\"probe\"]\n");
    let dir = env.paths().plugins_dir().join("probe");
    let script = r#"
import json, os, socket
def to(path):
    try:
        s = socket.socket(socket.AF_UNIX); s.settimeout(20); s.connect(path)
        return "reached"
    except Exception as e:
        return str(e)
def read(path):
    try:
        return open(path).read()
    except Exception as e:
        return str(e)
at = os.environ["TERMOS_PLUGIN_DATA"]
out = {"own": to(os.environ["TERMOS_SOCKET"]), "session": to("SESSION"),
       "beside": read(at + "/../../secret"), "key": read(os.environ["HOME"] + "/.ssh/key")}
open(at + "/tmp", "w").write(json.dumps(out)); os.rename(at + "/tmp", at + "/out")
import time; time.sleep(600)
"#;
    let script = script.replace("SESSION", &env.socket().display().to_string());
    write(&dir.join("probe.py"), &script);
    write(
        &dir.join("plugin.toml"),
        "name = \"probe\"\nexec = [\"python3\", \"probe.py\"]\n",
    );
    write(&env.path().join(".ssh/key"), CANARY);
    let state = env.paths().state_dir;
    write(&state.join("secret"), CANARY);
    assert!(env.run(&["new", "-d"]).status.success());
    let result = state.join("plugins/probe/out");
    until("the plugin", || result.exists().then_some(()));
    let text = std::fs::read_to_string(&result).expect("read");
    let out: Value = serde_json::from_str(&text).expect("JSON");
    assert_eq!(out["own"], "reached", "{out}\n{}", refusals(20));
    assert_ne!(out["session"], "reached", "{out}");
    assert!(!text.contains(CANARY), "{out}");
    let list = until("how well it holds", || {
        let said = env.run(&["msg", "plugin.list"]).stdout;
        let list: Value = serde_json::from_slice(&said).ok()?;
        list[0]["sandbox"].is_string().then_some(list)
    });
    assert_eq!(list[0]["sandbox"], "full", "{list}");
}
