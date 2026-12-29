// SPDX-License-Identifier: GPL-3.0-or-later
//! What a program in the sandbox can still ask the Linux kernel for (D-167):
//! the filter for system calls, through the real `termos`.
//!
//! The program is this one. The tests marked `#[ignore]` are what it does in
//! there; the others start it with their names. The calls are harmless ones,
//! with null pointers or no descriptor: which error comes back says who
//! refused, the filter or the kernel behind it.
#![cfg(target_os = "linux")]

mod common;

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use common::Env;
use libc::c_long;

const TERMOS: &str = env!("CARGO_BIN_EXE_termos");
/// `CLONE_NEWUSER`
const NEW_USER: c_long = 0x1000_0000;
/// The kernel's numbers for 32-bit programs on x86.
#[cfg(target_arch = "x86_64")]
mod i386 {
    pub(super) const GETPID: i32 = 20;
    pub(super) const SOCKETCALL: i32 = 102;
    pub(super) const KEYCTL: i32 = 288;
    pub(super) const UNSHARE: i32 = 310;
    pub(super) const SOCKET: i32 = 359;
}

/// A folder to work in, or `None` where no filter can be: then the test says
/// so. CI says that there must be one.
fn sandbox() -> Option<(Arc<Env>, PathBuf)> {
    let env = Env::new("");
    let out = env.run(&["sandbox", "status"]);
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    if !said.contains("\nsystem calls: limited") {
        let must = std::env::var_os("TERMOS_REQUIRE_SANDBOX").is_some();
        assert!(!must, "no filter for system calls here: {said}");
        eprintln!("SKIPPED: {said}");
        return None;
    }
    let ws = env.path().join("ws");
    std::fs::create_dir(&ws).expect("mkdir");
    Some((env, ws))
}

/// The command line that has this program do `what`.
fn me(what: &str) -> Vec<String> {
    let me = std::env::current_exe().expect("this program");
    let me = me.to_str().expect("utf-8").to_owned();
    vec![
        me,
        "--ignored".into(),
        "--exact".into(),
        what.into(),
        "--nocapture".into(),
    ]
}

/// Runs `line` behind `before`, in `dir`.
fn termos(env: &Env, dir: &Path, before: &[&str], line: &[String]) -> Output {
    let mut all = before.to_vec();
    all.extend(line.iter().map(String::as_str));
    env.run_in(dir, &all)
}

/// The lines `= NAME NUMBER` a program of ours wrote.
fn answers(out: &Output) -> BTreeMap<String, i32> {
    let text = String::from_utf8_lossy(&out.stdout);
    let found: BTreeMap<_, _> = text
        .lines()
        .filter_map(|l| l.strip_prefix("= ")?.split_once(' '))
        .map(|(name, n)| (name.to_owned(), n.trim().parse().expect("a number")))
        .collect();
    assert!(out.status.success() && !found.is_empty(), "{out:?}");
    found
}

fn say(name: &str, n: impl std::fmt::Display) {
    println!("= {name} {n}");
}

/// Makes a call and says its error; 0 when it worked.
#[allow(unsafe_code)]
fn call(name: &str, nr: c_long, args: [c_long; 5]) {
    let [a, b, c, d, e] = args;
    // SAFETY: the callers pass numbers and null pointers only, so the kernel
    // writes nothing into this process.
    let r = unsafe { libc::syscall(nr, a, b, c, d, e) };
    let error = std::io::Error::last_os_error().raw_os_error();
    say(name, if r < 0 { error.unwrap_or(-1) } else { 0 });
}

/// `Seccomp: …` and `Seccomp_filters: …` of this process.
fn filters() {
    let status = std::fs::read_to_string("/proc/self/status").expect("status");
    for l in status.lines() {
        if let Some((name @ ("Seccomp" | "Seccomp_filters"), n)) = l.split_once(':') {
            say(name, n.trim());
        }
    }
}

#[test]
#[ignore = "started in the sandbox by the others"]
fn tries() {
    // The harness has begun a line.
    println!();
    filters();
    let none = [0; 5];
    call("keyctl", libc::SYS_keyctl, [0, -3, 0, 0, 0]);
    call("io_uring", libc::SYS_io_uring_setup, none);
    call("perf", libc::SYS_perf_event_open, none);
    call("mount", libc::SYS_mount, none);
    call("clone3", libc::SYS_clone3, none);
    // No terminal at all: the kernel itself would say EBADF.
    for (name, request) in [("types", 0x5412), ("types-high", 0x1_0000_5412)] {
        call(name, libc::SYS_ioctl, [-1, request, 0, 0, 0]);
    }
    for (name, family, kind, protocol) in [
        ("vsock", 40, 1, 0),
        ("alg", 38, 5, 0),
        ("packet", 2, 10, 0x300),
        ("netfilter", 16, 3, 12),
        ("routes", 16, 3, 0),
        ("tcp", 2, 1, 0),
        ("unix", 1, 1, 0),
    ] {
        call(name, libc::SYS_socket, [family, kind, protocol, 0, 0]);
    }
    call("unshare", libc::SYS_unshare, [NEW_USER, 0, 0, 0, 0]);
}

#[test]
fn a_command_cannot_ask_for_these() {
    let Some((env, ws)) = sandbox() else { return };
    let run = ["sandbox", "run", "--"];
    let got = answers(&termos(&env, &ws, &run, &me("tries")));
    for (name, want) in [
        ("Seccomp", 2),
        ("keyctl", libc::EPERM),
        ("io_uring", libc::EPERM),
        ("perf", libc::EPERM),
        ("mount", libc::EPERM),
        ("unshare", libc::EPERM),
        ("clone3", libc::ENOSYS),
        ("types", libc::EPERM),
        ("types-high", libc::EPERM),
        ("vsock", libc::EAFNOSUPPORT),
        ("alg", libc::EAFNOSUPPORT),
        // The kernel's own answer here is EPERM.
        ("packet", libc::EPROTONOSUPPORT),
        ("netfilter", libc::EPROTONOSUPPORT),
        ("routes", 0),
        ("tcp", 0),
        ("unix", 0),
    ] {
        assert_eq!(got.get(name), Some(&want), "{name}: {got:?}");
    }
}

/// An agent CLI makes sandboxes of its own ([`termos_ai::sandbox::around`]).
#[test]
fn a_cli_keeps_its_namespaces() {
    let Some((env, ws)) = sandbox() else { return };
    let run = ["sandbox-exec", "--scopes-only", "--"];
    let got = answers(&termos(&env, &ws, &run, &me("tries")));
    for (name, want) in [
        ("Seccomp", 2),
        ("keyctl", libc::EPERM),
        ("io_uring", libc::EPERM),
        ("types", libc::EPERM),
        ("packet", libc::EPROTONOSUPPORT),
        ("netfilter", libc::EPROTONOSUPPORT),
        // The kernel's own answers to nothing.
        ("clone3", libc::EINVAL),
        ("mount", libc::EFAULT),
    ] {
        assert_eq!(got.get(name), Some(&want), "{name}: {got:?}");
    }
    // It works, or there is more than one thread.
    assert_ne!(got["unshare"], libc::EPERM, "{got:?}");
}

/// A call as a 32-bit program makes it. The answer, or minus an error.
#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
fn as_32_bit(nr: i32, a: i32, b: i32) -> i32 {
    let r: i32;
    // SAFETY: numbers and null pointers only, as in `call`. The compiler
    // keeps `rbx`, which has the first argument: it is put back at once.
    unsafe {
        std::arch::asm!(
            "xchg rbx, {a}",
            "int 0x80",
            "xchg rbx, {a}",
            a = inout(reg) i64::from(a) => _,
            inout("eax") nr => r,
            in("ecx") b,
            in("edx") 0,
            in("esi") 0,
            in("edi") 0,
            out("r8") _, out("r9") _, out("r10") _, out("r11") _,
        );
    }
    r
}

#[cfg(target_arch = "x86_64")]
#[test]
#[ignore = "started in the sandbox by the others"]
fn tries_as_32_bit() {
    println!();
    say("getpid", i32::from(as_32_bit(i386::GETPID, 0, 0) > 0));
    for (name, nr, a) in [
        ("keyctl", i386::KEYCTL, 0),
        ("vsock", i386::SOCKET, 40),
        ("socketcall", i386::SOCKETCALL, 1),
        ("bind", i386::SOCKETCALL, 2),
        ("unshare", i386::UNSHARE, NEW_USER as i32),
    ] {
        say(name, -as_32_bit(nr, a, 1));
    }
}

#[cfg(target_arch = "x86_64")]
#[test]
fn thirty_two_bit_calls_are_no_way_around() {
    let Some((env, ws)) = sandbox() else { return };
    let line = me("tries_as_32_bit");
    // A kernel without 32-bit programs ends whoever asks like this.
    let outside = Command::new(&line[0]).args(&line[1..]).output();
    let outside = outside.expect("this program");
    if !outside.status.success() {
        eprintln!("SKIPPED: this kernel runs no 32-bit programs: {outside:?}");
        return;
    }
    let got = answers(&termos(&env, &ws, &["sandbox", "run", "--"], &line));
    for (name, want) in [
        ("getpid", 1),
        ("keyctl", libc::EPERM),
        ("unshare", libc::EPERM),
        ("vsock", libc::EAFNOSUPPORT),
        ("socketcall", libc::EPERM),
        // Of a socket that is there already: the kernel looks at the pointer.
        ("bind", libc::EFAULT),
    ] {
        assert_eq!(got.get(name), Some(&want), "{name}: {got:?}");
    }
}

/// Types `typed` and Enter into the terminal it was started from.
#[test]
#[ignore = "started in the sandbox by the others"]
#[allow(unsafe_code)]
fn types() {
    println!();
    for c in b"typed\n" {
        // SAFETY: the call reads one byte, which `c` points to.
        let r = unsafe { libc::ioctl(0, libc::TIOCSTI, std::ptr::from_ref(c)) };
        if r != 0 {
            let error = std::io::Error::last_os_error().raw_os_error();
            return say("typed", error.unwrap_or(-1));
        }
    }
    say("typed", 0);
}

/// What a command leaves in the terminal, the user's shell runs once it is
/// over, outside of the sandbox.
#[test]
fn a_command_does_not_type_into_the_terminal() {
    let Some((env, ws)) = sandbox() else { return };
    let pair = portable_pty::native_pty_system()
        .openpty(portable_pty::PtySize::default())
        .expect("openpty");
    let me = me("types").join(" ");
    // Each `read` gets what was typed there, else what the user types.
    let script = format!(
        "{me}; echo first; read -r a; echo \"outside [$a]\"; [ \"$a\" = typed ] && read -r a
         {TERMOS} sandbox run -- {me}; echo second; read -r b; echo \"inside [$b]\""
    );
    let mut cmd = portable_pty::CommandBuilder::new("/bin/sh");
    cmd.args(["-c", &script]);
    cmd.cwd(&ws);
    for (k, v) in env.vars() {
        cmd.env(k, v);
    }
    let mut child = pair.slave.spawn_command(cmd).expect("sh");
    drop(pair.slave);
    let mut from = pair.master.try_clone_reader().expect("reader");
    let mut to = pair.master.take_writer().expect("writer");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut chunk = [0; 4096];
        while let Ok(n @ 1..) = from.read(&mut chunk) {
            if tx.send(chunk[..n].to_vec()).is_err() {
                return;
            }
        }
    });
    let mut said = String::new();
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut wait_for = |what: &str| {
        while !said.contains(what) {
            let left = deadline.saturating_duration_since(Instant::now());
            let more = rx.recv_timeout(left);
            let more = more.unwrap_or_else(|e| panic!("no {what:?} ({e}): {said}"));
            said.push_str(&String::from_utf8_lossy(&more));
        }
        said.clone()
    };
    wait_for("first\r\n");
    to.write_all(b"user\n").expect("write");
    let outside = wait_for("outside [");
    wait_for("second\r\n");
    to.write_all(b"user\n").expect("write");
    let all = wait_for("inside [user]");
    child.wait().expect("sh");
    let answer = |text: &str| {
        let at = text.rfind("= typed ").expect("an answer") + "= typed ".len();
        text[at..].lines().next().map(str::to_owned)
    };
    if answer(&outside).as_deref() == Some("0") {
        assert!(all.contains("outside [typed]"), "{all}");
    } else {
        eprintln!("this kernel lets no program type into a terminal: {outside}");
    }
    // Whatever the kernel's setting is: that would be EIO.
    assert_eq!(answer(&all), Some(libc::EPERM.to_string()), "{all}");
}

#[test]
#[ignore = "started in the sandbox by the others"]
fn works() {
    println!();
    let sum: i32 = (0..8)
        .map(|n| std::thread::spawn(move || n))
        .map(|t| t.join().expect("thread"))
        .sum();
    say("threads", sum);
    let (mut a, mut b) = std::os::unix::net::UnixStream::pair().expect("a pair");
    a.write_all(b"x").expect("write");
    b.read_exact(&mut [0]).expect("read");
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").expect("udp");
    socket
        .send_to(b"x", socket.local_addr().expect("address"))
        .expect("send");
    socket.recv(&mut [0]).expect("receive");
    let child = Command::new("true").status().expect("a program");
    say("child", i32::from(child.success()));
}

#[test]
fn everyday_tools_go_on() {
    let Some((env, ws)) = sandbox() else { return };
    let run = ["sandbox", "run", "--"];
    let got = answers(&termos(&env, &ws, &run, &me("works")));
    assert_eq!((got["threads"], got["child"]), (28, 1), "{got:?}");
    std::fs::write(ws.join("a.c"), "int main(void) { return 0; }\n").expect("write");
    for (tool, script) in [
        ("git", "git init -q repo && git -C repo status"),
        ("cc", "cc -g -o a a.c && ./a"),
        ("strace", "strace -f -o trace sh -c 'true | true'"),
        (
            "gdb",
            "gdb -nx -batch -ex run /bin/true 2>&1 | grep 'exited normally'",
        ),
        (
            "python3",
            "python3 -c 'import multiprocessing as m; m.Lock(); m.Pipe(); m.Queue()'",
        ),
    ] {
        let sh = |before: &[&str]| {
            let mut c = Command::new(before[0]);
            c.args(&before[1..]).args(["sh", "-c", script]);
            c.current_dir(&ws).stdin(Stdio::null());
            c.output().expect("sh")
        };
        // Not there, or it does not work here anyway.
        if !sh(&["env"]).status.success() {
            eprintln!("SKIPPED: {tool}");
            continue;
        }
        let _ = std::fs::remove_dir_all(ws.join("repo"));
        let out = sh(&[TERMOS, "sandbox", "run", "--"]);
        assert!(out.status.success(), "{tool}: {out:?}");
    }
}

/// Runs `$TRY` as on an older kernel: `$OLDER` says what it does not know.
/// This process gets a filter that answers for it.
#[test]
#[ignore = "started by the others"]
#[allow(unsafe_code)]
fn on_an_older_kernel() {
    use std::os::unix::process::CommandExt as _;
    // The call, where its flags are, and which of them work.
    let (nr, flags, works) = match std::env::var("OLDER").as_deref() {
        Ok("filters") => (libc::SYS_seccomp, 24, None),
        // `seccomp` with flags, new in Linux 4.17.
        Ok("flags") => (libc::SYS_seccomp, 24, Some(0)),
        Ok("landlock") => (libc::SYS_landlock_create_ruleset, 32, None),
        other => panic!("{other:?}"),
    };
    let step = |code, k, jt, jf| libc::sock_filter { code, jt, jf, k };
    let (load, is, end) = (0x20, 0x15, 0x06);
    let nr = u32::try_from(nr).expect("a number");
    let error = |e: i32| 0x0005_0000 | e.unsigned_abs();
    let allow = 0x7fff_0000;
    let (known, unknown) = match works {
        Some(flags) => (flags, error(libc::EINVAL)),
        None => (u32::MAX, error(libc::ENOSYS)),
    };
    let mut code = [
        step(load, 0, 0, 0),
        step(is, nr, 0, 3),
        step(load, flags, 0, 0),
        step(is, known, 1, 0),
        step(end, unknown, 0, 0),
        step(end, allow, 0, 0),
    ];
    let program = libc::sock_fprog {
        len: 6,
        filter: code.as_mut_ptr(),
    };
    let (one, no): (libc::c_ulong, libc::c_ulong) = (1, 0);
    // SAFETY: the first takes numbers only; the second reads `program` and the
    // instructions it points to, which live until the end of this function.
    unsafe {
        assert_eq!(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, one, no, no, no), 0);
        let filter = libc::c_ulong::from(libc::SECCOMP_MODE_FILTER);
        let program = std::ptr::from_ref(&program);
        assert_eq!(libc::prctl(libc::PR_SET_SECCOMP, filter, program), 0);
    }
    let script = std::env::var("TRY").expect("$TRY");
    panic!("{}", Command::new("sh").args(["-c", &script]).exec());
}

/// Runs `script` where `older` is not there yet.
fn older(env: &Env, ws: &Path, older: &str, script: &str) -> Output {
    let line = me("on_an_older_kernel");
    let mut c = Command::new(&line[0]);
    c.args(&line[1..]).current_dir(ws);
    c.env("TRY", script).env("OLDER", older);
    for (k, v) in env.vars() {
        c.env(k, v);
    }
    c.output().expect("this program")
}

/// It is no condition for anything: commands run, and only the status says
/// what is missing.
#[test]
fn a_kernel_without_filters_runs_commands_as_before() {
    let Some((env, ws)) = sandbox() else { return };
    let tries = me("tries").join(" ");
    let script = format!("{TERMOS} sandbox status && {TERMOS} sandbox run -- {tries}");
    let run = |what| {
        let out = older(&env, &ws, what, &script);
        let said = String::from_utf8_lossy(&out.stdout).into_owned();
        (answers(&out), said)
    };
    let (got, said) = run("filters");
    assert!(
        said.contains("\nsystem calls: not limited (this kernel has no seccomp filters)\n"),
        "{said}"
    );
    assert_eq!(got["types"], libc::EBADF, "{said}");
    // Before Linux 4.17: the filter, without the flag.
    let (got, said) = run("flags");
    assert!(said.contains("\nsystem calls: limited"), "{said}");
    assert_eq!(got["types"], libc::EPERM, "{said}");
}

/// What a debugger would need of process 1.
#[test]
#[ignore = "started in the sandbox by the others"]
fn tries_process_1() {
    println!();
    let error = |r: std::io::Result<()>| match r {
        Ok(()) => 0,
        Err(e) => e.raw_os_error().unwrap_or(-1),
    };
    let mut write = std::fs::OpenOptions::new();
    let memory = write.write(true).open("/proc/1/mem").map(drop);
    say("memory", error(memory));
    let environment = std::fs::read("/proc/1/environ").map(drop);
    say("environment", error(environment));
}

/// bubblewrap's own has no filter, and its environment has every secret.
/// Landlock keeps commands out of it, but not on every kernel.
#[test]
fn process_1_is_no_way_around() {
    use termos_ai::sandbox::{self, Landlock, Network, around};

    let Some((env, ws)) = sandbox() else { return };
    let helper = Path::new(TERMOS);
    let caps = sandbox::probe_now(Some(helper));
    if caps.bwrap.is_none() {
        eprintln!("SKIPPED: no bubblewrap");
        return;
    }
    let tries = me("tries_process_1");
    let refused = |out: Output| {
        let got = answers(&out);
        let want = (libc::EACCES, libc::EACCES);
        assert_eq!((got["memory"], got["environment"]), want, "{out:?}");
    };
    refused(termos(&env, &ws, &["sandbox", "run", "--"], &tries));
    let run = format!("{TERMOS} sandbox run -- ");
    refused(older(
        &env,
        &ws,
        "landlock",
        &(run.clone() + &tries.join(" ")),
    ));
    // Around a CLI only Landlock's scopes are there, since Linux 6.12.
    let spec = sandbox::Spec {
        workspace: ws.clone(),
        writable: Vec::new(),
        readable: Vec::new(),
        hidden: Vec::new(),
        hide_sockets: false,
        network: Network::Full,
        cwd: ws.clone(),
        keep_env: true,
        git_writable: false,
    };
    for landlock in [Landlock::Partial, Landlock::None] {
        let caps = sandbox::Capabilities {
            landlock,
            ..caps.clone()
        };
        let cli = around::Cli { headless: true };
        let line = around::wrap_cli(&spec, &[], &caps, helper, cli, &tries);
        let line = line.expect("wrapped").join(" ");
        refused(older(&env, &ws, "landlock", &line));
    }

    // The helper does there what bubblewrap's does.
    let ends = |script: &str| {
        let line = format!("{run} sh -c '{script}'");
        older(&env, &ws, "landlock", &line).status.code()
    };
    assert_eq!(ends("exit 7"), Some(7));
    assert_eq!(ends("kill -KILL $$"), Some(137));
    // A process whose parent is gone does not stay in the list for ever.
    let left = "p=$(true & echo $!); timeout 30 sh -c \"while [ -e /proc/$p ]; do :; done\"";
    assert_eq!(ends(left), Some(0));
    let line = format!("{run} /not/there");
    let out = older(&env, &ws, "landlock", &line);
    assert_eq!(out.status.code(), Some(127), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains(around::CANNOT_RUN));
}

#[test]
fn status_says_whether_calls_are_limited() {
    let Some((env, _)) = sandbox() else { return };
    let said = |args: &[&str]| {
        let out = env.run(args);
        assert!(out.status.success(), "{out:?}");
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let status = said(&["sandbox", "status"]);
    // Scripts and tests read its beginning.
    assert!(status.starts_with("sandbox: ") || status.starts_with("no sandbox"));
    let last = status.lines().last();
    assert_eq!(
        last,
        Some("system calls: limited (perf, rr and other sandboxes do not work in it)")
    );
    assert_eq!(said(&["sandbox-exec", "--probe-calls"]), "calls: limited\n");
    // A server from before an update takes one line only.
    assert_eq!(said(&["sandbox-exec", "--probe"]).lines().count(), 1);
}
