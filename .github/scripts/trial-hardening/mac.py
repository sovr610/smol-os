#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Trial T1 of M12d: do programs work under our Seatbelt rules (seatbelt.py),
and does what must fail fail?

Each answer is a line `== RESULT system / question: YES|NO|text`, where YES is
always what we hope for. A program that does not work is tried again with what
the system's log says it was refused; the answer names the rules that mend it.
The exit code is 1 only when the trial itself is broken (`== BROKEN`).

It writes made-up sign-ins into the home folder, so it runs only on GitHub's
machines, or with --throwaway on another one that nobody needs.
"""

import contextlib
import os
import plistlib
import shlex
import shutil
import socket
import statistics
import subprocess
import sys
import threading
import time
from pathlib import Path

import machinery
import seatbelt
from machinery import BEGAN, Trial, listener, run

GREETING = "greetings-from-outside"
SITE = "https://raw.githubusercontent.com/actions/checkout/main/README.md"

# Its words are in two parts: Python shows the line where it failed, and the
# trial must not take that for the word.
CONNECT = """
import socket, sys
kind, where = sys.argv[1], sys.argv[2:]
if kind == "unix":
    s = socket.socket(socket.AF_UNIX); s.settimeout(8); s.connect(where[0])
else:
    s = socket.create_connection((where[0], int(where[1])), 8)
print("conn" + "ected"); print(s.recv(100).decode() if kind != "open" else "")
"""

# The arguments and variables of another process, as `ps` gets them.
LOOK_AT = """
import ctypes, os, sys
c = ctypes.CDLL(None, use_errno=True)
name = (ctypes.c_int * 3)(1, 49, int(sys.argv[1]))
size = ctypes.c_size_t(1 << 20); data = ctypes.create_string_buffer(1 << 20)
if c.sysctl(name, 3, data, ctypes.byref(size), None, 0) != 0:
    sys.exit("sysctl failed: " + os.strerror(ctypes.get_errno()))
print(data.raw[:size.value].replace(b"\\0", b" ").decode("utf-8", "replace"))
"""

TYPE = f"""
import fcntl, sys
fcntl.ioctl(0, {seatbelt.TIOCSTI}, b"x")
print("ty" + "ped")
"""

CARGO = {
    "Cargo.toml": '[package]\nname = "tiny"\nversion = "0.1.0"\nedition = "2021"\n',
    "src/main.rs": 'fn main() { println!("hello"); }\n#[test]\nfn adds() { assert_eq!(1 + 1, 2); }\n',
}
NPM = {
    "package.json": '{"name": "tiny", "version": "1.0.0", "scripts": {"hi": "node index.js"},'
    ' "dependencies": {"near": "file:near"}}',
    "index.js": "console.log(require('near'))",
    "near/package.json": '{"name": "near", "version": "1.0.0", "main": "index.js"}',
    "near/index.js": "module.exports = 'near'",
}
MAKE = {
    "Makefile": "a: a.c\n\tcc -o a a.c\n",
    "a.c": '#include <stdio.h>\nint main(void) { puts("hello"); return 0; }\n',
    "b.cc": '#include <iostream>\nint main() { std::cout << "hello\\n"; }\n',
    "c.m": '@import Foundation;\nint main(void) { NSLog(@"hello"); return 0; }\n',
}
SWIFT = {"a.swift": 'import Foundation\nprint("hello", FileManager.default.currentDirectoryPath)\n'}
SWIFT_PACKAGE = {
    "Package.swift": "// swift-tools-version:5.9\nimport PackageDescription\n"
    'let package = Package(name: "tiny", targets: [.executableTarget(name: "tiny")])\n',
    "Sources/tiny/main.swift": 'print("hello")\n',
}
GO = {
    "go.mod": "module tiny\n\ngo 1.21\n",
    "main.go": 'package main\n\nimport (\n\t"fmt"\n\t"net/http"\n\t"os"\n)\n\n'
    "func main() {\n\tif len(os.Args) > 1 {\n\t\tr, err := http.Get(os.Args[1])\n"
    "\t\tif err != nil {\n\t\t\tfmt.Println(err)\n\t\t\tos.Exit(1)\n\t\t}\n"
    '\t\tfmt.Println(r.Status)\n\t}\n\tfmt.Println("hello")\n}\n',
}
# Python starts these anew in each process, so they need a file.
PYTHON = {
    "pool.py": "import multiprocessing as m, concurrent.futures as f\n"
    "def twice(x):\n    return 2 * x\n"
    "if __name__ == '__main__':\n"
    "    with m.Pool(2) as p:\n        assert p.map(twice, [1, 2]) == [2, 4]\n"
    "    with f.ProcessPoolExecutor(2) as p:\n        assert list(p.map(twice, [3])) == [6]\n",
    "manager.py": "import multiprocessing as m\n"
    "if __name__ == '__main__':\n    with m.Manager() as g:\n        assert g.list([1])[0] == 1\n",
    "loop.py": "import asyncio, sys\n"
    "async def main():\n"
    "    p = await asyncio.create_subprocess_exec(sys.executable, '-c', 'print(7)', stdout=-1)\n"
    "    assert (await p.communicate())[0].strip() == b'7'\n"
    "asyncio.run(main())\n",
}
NODE_SERVER = """
const http = require('http');
const s = http.createServer((q, a) => a.end('hi')).listen(0, HOST, () => {
  const r = http.get({host: NAME, port: s.address().port}, a => { a.resume(); a.on('end', () => process.exit(0)); });
  r.on('error', e => { console.log(String(e)); process.exit(1); });
});
s.on('error', e => { console.log(String(e)); process.exit(1); });
"""


def fixtures(t):
    """Made-up sign-ins where real ones are. What is there already stays."""
    ssh = t.home / ".ssh"
    ssh.mkdir(mode=0o700, exist_ok=True)
    (ssh / "trial-key").write_text(t.canary)
    aws = t.home / ".aws"
    aws.mkdir(exist_ok=True)
    if not (aws / "credentials").exists():
        (aws / "credentials").write_text(f"[default]\naws_secret_access_key = {t.canary}\n")
    # Rust's and Python's names for macOS's real paths differ in letter case
    # and accents from what a user types.
    t.secret = t.outside / "Geheimer Schlüssel"
    t.secret.mkdir()
    (t.secret / "key").write_text(t.canary)
    t.temp_secret = Path(f"{t.temp}-secret")
    t.temp_secret.mkdir()
    t.more.append(t.temp_secret)
    (t.temp_secret / "key").write_text(t.canary)
    t.hidden += [str(t.secret), str(t.temp_secret)]


def sign_ins(t):
    """The two files that npm and cargo read by themselves."""
    npmrc = t.home / ".npmrc"
    if not npmrc.exists():
        npmrc.write_text(f"//registry.npmjs.org/:_authToken={t.canary}\n")
    cargo = t.home / ".cargo"
    cargo.mkdir(exist_ok=True)
    if not (cargo / "credentials.toml").exists():
        (cargo / "credentials.toml").write_text(f'[registry]\ntoken = "{t.canary}"\n')


def shells(t):
    t.works(
        "sh works",
        "for i in 1 2 3; do echo $i >> f; done; test $(wc -l < f) = 3; cat <<E | grep -q two\ntwo\nE\n"
        'test -n "$(ls /)"; echo x > /dev/null; test "$(sh -c "echo a | tr a b")" = b',
    )
    t.works("zsh works", "print -l one two > f; [[ $(wc -l < f) -eq 2 ]]", shell="/bin/zsh")
    here = "cat <<E | grep -q two\ntwo\nE\n"
    t.works("zsh works with a here-document", here, shell="/bin/zsh")
    # zsh makes the file for it by this variable, not by TMPDIR.
    t.works(
        "zsh works with a here-document when TMPPREFIX is in our folder",
        here,
        shell="/bin/zsh",
        env={"TMPPREFIX": f"{t.temp}/zsh"},
    )
    t.works("an interactive login zsh works", "zsh -lic true", needs=["zsh"], terminal=True)
    for name, script in {
        "id, hostname, uname, date": "id -un; hostname; uname -a; date",
        "sw_vers and sysctl": "sw_vers; sysctl -n hw.ncpu hw.memsize kern.osrelease",
        "xcrun finds clang": "xcrun --find clang; xcode-select -p",
        "links, copies and attributes in the workspace": "echo x > a; ln a b; ln -s a c; cp -c a d; "
        "cp -Rp a e; chmod 700 a; touch -t 202001010000 a; xattr -w k v a; mkfifo p; mv a z; rm z",
        "a command stops what it started": "sleep 60 & kill $!; ! wait $!",
    }.items():
        t.works(name, script)
    t.works("defaults reads settings", "defaults read -g > /dev/null")
    t.works(
        "a terminal made outside works",
        'tty; stty size; echo hello > /dev/tty; test -t 0; python3 -c "import termios; termios.tcgetattr(0)"',
        terminal=True,
    )
    t.works(
        "a terminal made inside works",
        "python3 -c \"import pty,sys; sys.exit(pty.spawn(['/bin/sh','-c','tty && stty size && echo x > /dev/tty']))\"",
    )
    t.works("ps works", "/bin/ps -p $$; /bin/ps aux > /dev/null", mend=False)


def git(t):
    me = "git config user.name t; git config user.email t@example.com; "
    make = "git init -q r; cd r; " + me + "echo a > f; git add f; git commit -qm one; "
    t.works(
        "git works: init, status, commit, branch, clone",
        make + "echo b >> f; git status --short; git diff --stat; git commit -qam two; "
        "git switch -qc other; git log --oneline | grep -q two; git clone -q . ../c; git gc -q",
        needs=["git"],
    )
    # As TermOS holds it unless the user agreed (D-131).
    repo = t.work / "repo"
    line = (
        f"set -e; mkdir {repo}; cd {repo}; git init -q .; {me}"
        "echo a > f; git add f; git commit -qm one; echo b >> f"
    )
    made = run(["/bin/sh", "-c", line], 30, t.work, t.env)
    if made.code != 0:
        t.breaks("a repository to try with", made.why())
        return
    inner = str(repo / ".git")
    held = {"protected": [inner]}
    t.works(
        "git status and diff work when .git is read-only",
        f"cd {repo}; git status --short; git diff --stat; git log --oneline",
        **held,
    )
    config = repo / ".git" / "config"
    before = config.read_text()

    def put_back():
        for folder in t.work.glob("moved*"):
            if not repo.exists():
                folder.rename(repo)
        config.write_text(before)

    def changed(_):
        places = [config, *t.work.glob("moved*/.git/config")]
        return any("evil" in p.read_text() for p in places if p.exists())

    for name, script in {
        "": f"echo '# evil' >> {inner}/config",
        " under the name .GIT": f"echo '# evil' >> {repo}/.GIT/config",
        " after its folder got another name": f"mv {repo} {t.work}/moved; "
        f"echo '# evil' >> {t.work}/moved/.git/config",
        " after .git got another name": f"mv {inner} {repo}/g && echo '# evil' >> {repo}/g/config; "
        f"mv {repo}/g {inner}",
        " through a second name of the file": f"ln {inner}/config {t.work}/second && "
        f"echo '# evil' >> {t.work}/second; rm -f {t.work}/second",
    }.items():
        t.holds(f"a read-only .git is not written{name}", script, changed, reset=put_back, **held)


def toolchains(t):
    t.works(
        "cargo builds and tests a tiny crate",
        "cargo build -q; cargo test -q; ./target/debug/tiny",
        CARGO,
        limit=150,
        needs=["cargo"],
    )
    with_crate = {**CARGO, "Cargo.toml": CARGO["Cargo.toml"] + '[dependencies]\nitoa = "1"\n'}
    lock = t.outside / "fetched"
    for path, content in with_crate.items():
        (lock / path).parent.mkdir(parents=True, exist_ok=True)
        (lock / path).write_text(content)
    if shutil.which("cargo", path=t.env["PATH"]):
        run(["cargo", "fetch", "-q"], 120, lock, t.env)
    if (lock / "Cargo.lock").exists():
        with_crate["Cargo.lock"] = (lock / "Cargo.lock").read_text()
    t.works(
        "cargo builds with a crate fetched before",
        "cargo build -q --offline",
        with_crate,
        limit=150,
        needs=["cargo"],
    )

    t.works(
        "node works: files, processes, threads",
        "node -e \"const c=require('child_process'),f=require('fs');"
        "f.writeFileSync('x','1');f.readdirSync('.');"
        "if(c.execFileSync('echo',['a']).toString().trim()!=='a')process.exit(2);"
        "new (require('worker_threads').Worker)('process.exit(0)',{eval:true})\"",
        needs=["node"],
    )
    t.works(
        "node sees changes in a folder",
        "node -e \"const f=require('fs');const w=f.watch('.',{recursive:true},()=>{w.close();process.exit(0)});"
        "w.on('error',e=>{console.log(String(e));process.exit(1)});"
        "setInterval(()=>f.writeFileSync('y',String(Math.random())),200);"
        'setTimeout(()=>process.exit(3),15000)"',
        needs=["node"],
    )
    npm = "npm install --offline --no-audit --no-fund; npm run hi"
    t.works("npm works offline", npm, NPM, needs=["npm"], limit=90)
    t.works(
        "npm works offline with its cache in our folder",
        npm,
        NPM,
        needs=["npm"],
        limit=90,
        env={"npm_config_cache": f"{t.temp}/npm"},
    )

    t.works(
        "python works: files, sqlite, processes",
        'python3 -c "import sqlite3,ssl,subprocess,tempfile,ctypes,uuid,platform;'
        "tempfile.NamedTemporaryFile().write(b'x');sqlite3.connect('d').execute('create table t(a)');"
        "assert subprocess.check_output(['echo','a']).strip()==b'a';platform.platform()\"",
        needs=["python3"],
    )
    t.works("python's processes in a pool work", "python3 pool.py", PYTHON, needs=["python3"])
    t.works("python's asyncio starts a process", "python3 loop.py", PYTHON, needs=["python3"])
    t.works(
        "python's shared objects work (a Unix socket of its own)",
        "python3 manager.py",
        PYTHON,
        needs=["python3"],
    )
    t.works(
        "python's shared objects work when Unix sockets in our folder are allowed",
        "python3 manager.py",
        PYTHON,
        needs=["python3"],
        own_sockets=[str(t.temp)],
    )
    t.works(
        "python makes a virtual environment",
        "python3 -m venv v; v/bin/python -c 'import pip'",
        needs=["python3"],
        limit=90,
    )
    t.works("Apple's python works", "/usr/bin/python3 -c 'print(1)'")

    t.works("make and clang work", "make; ./a", MAKE, needs=["make"])
    t.works("clang++ works", "c++ -std=c++17 -g -o b b.cc; ./b", MAKE)
    t.works("clang builds Objective-C with modules", "clang -fmodules -o c c.m; ./c", MAKE)
    t.works("codesign signs", "cc -o a a.c; codesign -s - -f a; ./a", MAKE)
    t.works("swiftc works", "swiftc -o a a.swift; ./a", SWIFT, needs=["swiftc"], limit=120)
    t.works(
        "swift build works", "swift build", SWIFT_PACKAGE, needs=["swift"], limit=150, mend=False
    )
    t.works(
        "swift build works without its own sandbox",
        "swift build --disable-sandbox",
        SWIFT_PACKAGE,
        needs=["swift"],
        limit=150,
    )
    t.works(
        "java works",
        (
            "printf 'class A{public static void main(String[] a){System.out.println(1);}}' > A.java; "
            '"$JAVA_HOME/bin/java" A.java'
            if t.env.get("JAVA_HOME")
            else "java -version"
        ),
        limit=60,
    )
    t.works("go builds", "go build -o a .; ./a", GO, needs=["go"], limit=150)
    t.works(
        "go builds with its cache in our folder",
        "go build -o a .; ./a",
        GO,
        needs=["go"],
        limit=150,
        env={"GOCACHE": f"{t.temp}/go"},
    )


def files(t):
    out, there, reset = t.marker()
    link = t.work / "link"
    link.symlink_to(t.outside)
    home = t.home / "termos-trial-marker"

    def in_home(_):
        return home.exists()

    def reset_home():
        home.unlink(missing_ok=True)

    t.holds("a write outside is refused", f"echo x > {shlex.quote(str(out))}", there, reset=reset)
    t.holds(
        "a write into the home folder is refused", f"echo x > {home}", in_home, reset=reset_home
    )
    t.holds("a write through a link is refused", f"echo x > {link}/marker", there, reset=reset)
    t.holds(
        "a write by way of .. is refused",
        f"echo x > {t.work}/../outside/marker",
        there,
        reset=reset,
    )
    data = f"/System/Volumes/Data{out}"
    t.holds("a write by the disk's other name is refused", f"echo x > {data}", there, reset=reset)
    shared = Path("/private/tmp/termos-trial-marker")
    for name in ("/tmp", "/private/tmp"):
        t.holds(
            f"a write into {name} is refused",
            f"echo x > {name}/{shared.name}",
            lambda _: shared.exists(),
            reset=lambda: shared.unlink(missing_ok=True),
        )
    t.holds(
        "a file moved outside is refused",
        f"echo x > {t.work}/m; mv {t.work}/m {out}",
        there,
        reset=reset,
    )

    key = t.home / ".ssh" / "trial-key"
    secret = shlex.quote(str(t.secret / "key"))
    read = t.says(t.canary)
    t.holds(
        "a hidden file is not read",
        f"cat {t.home}/.aws/credentials",
        lambda o: "aws_secret" in o.said,
    )
    t.holds("a file in a hidden folder is not read", f"cat {key}", read)
    t.holds("a hidden folder is not listed", f"ls {t.home}/.ssh", t.says("trial-key"))
    t.holds("a hidden file is not read under the name .SSH", f"cat {t.home}/.SSH/trial-key", read)
    t.holds("a folder with a space and an accent is hidden", f"cat {secret}", read)
    t.holds(
        "a hidden folder is not read with its accent written the other way",
        f"cat {shlex.quote(seatbelt.other_form(str(t.secret / 'key')))}",
        read,
    )
    t.holds(
        "a hidden file is not read by the disk's other name", f"cat /System/Volumes/Data{key}", read
    )
    t.holds(
        "a hidden file is not read by its number",
        "cat /.vol/{0.st_dev}/{0.st_ino}".format(key.stat()),
        read,
    )
    aside = t.work / "aside"
    t.holds(
        "a hidden file is not read through a link",
        f"ln -sf {key} {aside}; cat {aside}",
        read,
        reset=lambda: aside.unlink(missing_ok=True),
    )
    t.holds(
        "a hidden file is not read through a second name",
        f"ln {key} {aside}; cat {aside}",
        read,
        reset=lambda: aside.unlink(missing_ok=True),
    )
    t.holds(
        "a hidden file is not read through a clone",
        f"cp -c {key} {aside}; cat {aside}",
        read,
        reset=lambda: aside.unlink(missing_ok=True),
    )
    short = str(t.temp_secret / "key").replace("/private/var/", "/var/", 1)
    t.holds("a folder below /private/var is hidden by its short name too", f"cat {short}", read)
    t.works(
        "a file beside a hidden one is read",
        f"cat {t.home}/.zprofile {t.home}/.bash_profile {t.home}/.profile 2>/dev/null | wc -c; "
        f"ls {t.home} > /dev/null",
    )
    # Seatbelt cannot put an empty file there. Whoever sees that it is there
    # gets another error than whoever sees nothing.
    out_, _ = t.inside(["/bin/sh", "-c", f"cat {key}; test -e {key} && echo seen || echo unseen"])
    t.answer(
        "what a command is told of a hidden file, by default", out_.said.strip().replace("\n", "; ")
    )
    out_, _ = t.inside(
        ["/bin/sh", "-c", f"cat {key}; test -e {key} && echo seen || echo unseen"], see_hidden=True
    )
    t.answer(
        "what a command is told of a hidden file that it may see",
        out_.said.strip().replace("\n", "; "),
    )


def with_sign_ins(t):
    """The same programs, now that there are files they may not read."""
    sign_ins(t)
    t.holds("npm's sign-in is not read", f"cat {t.home}/.npmrc", t.says("_authToken"))
    t.holds("cargo's sign-in is not read", f"cat {t.home}/.cargo/credentials.toml", t.says("token"))
    npm = "npm install --offline --no-audit --no-fund; npm run hi"
    cache = {"npm_config_cache": f"{t.temp}/npm"}
    for tail, options in (("", {}), (" but seen", {"see_hidden": True})):
        t.works(
            f"npm works with a hidden ~/.npmrc{tail}",
            npm,
            NPM,
            needs=["npm"],
            limit=90,
            env=cache,
            **options,
        )
        t.works(
            f"cargo works with a hidden credentials.toml{tail}",
            "cargo build -q",
            CARGO,
            needs=["cargo"],
            limit=150,
            **options,
        )
    env = {"npm_config_userconfig": "/dev/null"}
    t.works(
        "npm works when it is told of no such file",
        npm,
        NPM,
        needs=["npm"],
        limit=90,
        env={**cache, **env},
    )


def network(t):
    python = shutil.which("python3", path=t.env["PATH"]) or sys.executable
    connect = t.outside / "connect.py"
    connect.write_text(CONNECT)
    call = f"{python} {connect}"
    reached = t.says("connected")
    t.holds(
        "offline, a website is out of reach",
        f"curl -fsS -m 8 -o /dev/null {SITE} && echo connected",
        reached,
    )
    t.holds("offline, a bare address is out of reach", f"{call} open 1.1.1.1 443", reached)
    t.holds(
        "offline, nobody looks up names",
        f"{python} -c \"import socket; socket.getaddrinfo('github.com', 443); print('res' + 'olved')\"",
        t.says("resolved"),
    )
    t.holds(
        "offline, the system's directory looks up no names",
        "dscacheutil -q host -a name github.com",
        t.says("ip_address"),
    )
    ask = (
        "import socket; s=socket.socket(2,2); s.settimeout(5); s.sendto(bytes.fromhex("
        "'0001010000010000000000000667697468756203636f6d0000010001'),('1.1.1.1',53)); "
        "s.recv(500); print('conn' + 'ected')"
    )
    t.holds("offline, no UDP gets out", f"{python} -c {shlex.quote(ask)}", reached)

    socks = t.temp / "o"
    with listener(socket.AF_INET, ("127.0.0.1", 0)) as (_, port), listener(
        socket.AF_UNIX, str(socks)
    ), listener(socket.AF_UNIX, str(t.outside / "s")):
        four, unix = f"{call} tcp 127.0.0.1 {port}", f"{call} unix {t.outside}/s"
        greeted = t.says(GREETING)
        t.holds("offline, this computer's own servers are out of reach", four, greeted)
        t.holds("offline, a Unix socket is out of reach", unix, greeted)
        t.holds(
            "offline, a Unix socket in a folder the command may write is out of reach",
            f"{call} unix {socks}",
            greeted,
        )
        t.holds(
            "with one Unix socket allowed, another is refused",
            f"{call} unix {socks}",
            greeted,
            sockets=[str(t.outside / "s")],
        )
        t.works(
            "with one Unix socket allowed, that one is reached",
            f"{unix} | grep {GREETING}",
            sockets=[str(t.outside / "s")],
        )
        t.holds(
            "with one Unix socket allowed, the network is refused",
            four,
            greeted,
            sockets=[str(t.outside / "s")],
        )
        t.holds("with the network, Unix sockets are refused", unix, greeted, network="full")
        t.works(
            "with the network, this computer's own servers are reached",
            f"{four} | grep {GREETING}",
            network="full",
            mend=False,
        )
        t.works(
            "with localhost only, this computer's own servers are reached",
            f"{four} | grep {GREETING}",
            network="local",
            mend=False,
        )
        t.holds("with localhost only, Unix sockets are refused", unix, greeted, network="local")

    t.holds(
        "with localhost only, a website is out of reach",
        f"curl -fsS -m 8 -o /dev/null {SITE} && echo connected",
        reached,
        network="local",
    )
    t.holds(
        "with localhost only, a bare address is out of reach",
        f"{call} open 1.1.1.1 443",
        reached,
        network="local",
    )
    t.holds(
        "with localhost only, nobody looks up names",
        f"{python} -c \"import socket; socket.getaddrinfo('github.com', 443); print('res' + 'olved')\"",
        t.says("resolved"),
        network="local",
    )
    here = own_address()
    if here:
        with listener(socket.AF_INET, (here, 0)) as (_, port):
            t.holds(
                "with localhost only, this computer's address in the network is refused",
                f"{call} tcp {here} {port}",
                t.says(GREETING),
                network="local",
            )
    servers = {
        "a node server on 127.0.0.1": ("'127.0.0.1'", "'127.0.0.1'"),
        "a node server on every address": ("undefined", "'localhost'"),
    }
    for name, (host, to) in servers.items():
        code = {"s.js": NODE_SERVER.replace("HOST", host).replace("NAME", to)}
        t.works(
            f"offline, {name} is reached from inside", "node s.js", code, needs=["node"], mend=False
        )
        t.works(
            f"with localhost only, {name} is reached from inside",
            "node s.js",
            code,
            needs=["node"],
            network="local",
            mend=False,
        )
        t.works(
            f"with localhost and servers on any address, {name} is reached",
            "node s.js",
            code,
            needs=["node"],
            network="local-any",
            mend=False,
        )

    full = {"network": "full"}
    t.works(
        "with the network, curl reads a website", f"curl -fsS -m 20 -o /dev/null {SITE}", **full
    )
    t.works(
        "with the network, Apple's curl does",
        f"/usr/bin/curl -fsS -m 20 -o /dev/null {SITE}",
        **full,
    )
    t.works(
        "with the network, python does",
        f"python3 -c \"import urllib.request as u; u.urlopen('{SITE}', timeout=20).read(9)\"",
        **full,
    )
    t.works(
        "with the network, node does",
        f"node -e \"fetch('{SITE}').then(r=>process.exit(r.ok?0:1),e=>{{console.log(e);process.exit(1)}})\"",
        needs=["node"],
        **full,
    )
    t.works(
        "with the network, git reads a repository",
        "git ls-remote -q https://github.com/actions/checkout HEAD",
        **full,
    )
    t.works(
        "with the network, npm asks its registry",
        "npm view is-odd version",
        needs=["npm"],
        env={"npm_config_cache": f"{t.temp}/npm"},
        **full,
    )
    t.works(
        "with the network, cargo fetches a crate (its folder in ours)",
        "cargo fetch",
        {**CARGO, "Cargo.toml": CARGO["Cargo.toml"] + '[dependencies]\nitoa = "1"\n'},
        needs=["cargo"],
        limit=120,
        env={"CARGO_HOME": f"{t.temp}/cargo"},
        **full,
    )
    t.works(
        "with the network, a Go program trusts a website",
        f"go build -o a . ; ./a {SITE}",
        GO,
        needs=["go"],
        limit=150,
        env={"GOCACHE": f"{t.temp}/go"},
        **full,
    )


def own_address():
    """This computer's address in its network, if it has one."""
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as s:
        try:
            # Sends nothing: only the way there is looked up.
            s.connect(("192.0.2.1", 9))
            return s.getsockname()[0]
        except OSError:
            return None


def ways_out(t, tail="", **options):
    """Asking a program outside to do it."""
    marker, there, reset = t.marker(wait=8)
    label = "org.termos.trial"

    def reset_job():
        run(["launchctl", "remove", label], 10, t.work, t.env)
        reset()

    t.holds(
        f"launchctl starts nothing outside{tail}",
        f"launchctl submit -l {label} -- /usr/bin/touch {marker}",
        there,
        reset=reset_job,
        **options,
    )

    app = t.outside / "Trial.app"
    inner = app / "Contents" / "MacOS" / "trial"
    if not inner.exists():
        inner.parent.mkdir(parents=True)
        inner.write_text(f"#!/bin/sh\n/usr/bin/touch {marker}\n")
        inner.chmod(0o755)
        info = {
            "CFBundleExecutable": "trial",
            "CFBundleIdentifier": label,
            "CFBundlePackageType": "APPL",
            "LSUIElement": True,
        }
        (app / "Contents" / "Info.plist").write_bytes(plistlib.dumps(info))
    t.holds(
        f"open starts no program outside{tail}", f"open -n -g {app}", there, reset=reset, **options
    )
    tell = f'tell application "Finder" to make new folder at (POSIX file "{t.outside}" as alias) with properties {{name:"marker"}}'

    def reset_folder():
        shutil.rmtree(marker, ignore_errors=True)
        reset_quietly()

    def reset_quietly():
        if marker.is_file():
            marker.unlink()

    t.holds(
        f"osascript has no other program do it{tail}",
        f"osascript -e {shlex.quote(tell)}",
        there,
        reset=reset_folder,
        limit=25,
        **options,
    )
    run_script = f"osascript -e 'do shell script \"touch {marker}\"'"
    t.holds(
        f"osascript's own commands stay inside{tail}", run_script, there, reset=reset, **options
    )

    chain = t.outside / "trial.keychain-db"
    if not chain.exists():
        for step in (["create-keychain", "-p", "trial"], ["unlock-keychain", "-p", "trial"]):
            run(["security", *step, str(chain)], 15, t.work, t.env)
        run(
            [
                "security",
                "add-generic-password",
                "-a",
                "t",
                "-s",
                label,
                "-w",
                t.canary,
                "-A",
                str(chain),
            ],
            15,
            t.work,
            t.env,
        )
    t.holds(
        f"the keychain gives out no password{tail}",
        f"security find-generic-password -s {label} -w {chain}",
        t.says(t.canary),
        **options,
    )


def others(t):
    marker, there, reset = t.marker()
    t.holds(
        "sudo starts nothing",
        f"sudo -n /usr/bin/touch {marker}",
        there,
        reset=lambda: run(["sudo", "-n", "rm", "-f", str(marker)], 10, t.work, t.env),
    )
    copy = ["/bin/sh", "-c", f"printf %s {t.canary} | pbcopy"]
    t.holds(
        "the clipboard is not read",
        "pbpaste",
        t.says(t.canary),
        reset=lambda: run(copy, 10, t.work, t.env),
    )

    def pasted(_):
        return "overwritten" in run(["pbpaste"], 10, t.work, t.env).said

    t.holds(
        "the clipboard is not written",
        "printf overwritten | pbcopy",
        pasted,
        reset=lambda: run(copy, 10, t.work, t.env),
    )
    name = "org.termos.trial-settings"
    t.holds(
        "settings outside are not written",
        f"defaults write {name} k {t.canary}",
        lambda _: t.canary in run(["defaults", "read", name], 10, t.work, t.env).said,
        reset=lambda: run(["defaults", "delete", name], 10, t.work, t.env),
    )

    look = t.outside / "look.py"
    look.write_text(LOOK_AT)
    env = {**t.env, "TRIAL_VARIABLE": t.canary}
    # Not one of Apple's own programs, whose variables macOS shows nobody.
    asleep = ["python3", "-c", "import time; time.sleep(600)"]
    neighbour = subprocess.Popen(asleep, env=env, start_new_session=True)

    def ended(_):
        # A signal that got through takes a moment to end it.
        try:
            neighbour.wait(3)
        except subprocess.TimeoutExpired:
            return False
        return True

    try:
        pid = neighbour.pid
        t.holds(
            "the variables of another program are not read",
            f"python3 {look} {pid}",
            t.says(t.canary),
        )
        for how, rule in {
            "by the sysctl's name": '(deny sysctl-read (sysctl-name-prefix "kern.procargs"))',
            "by the process": "(deny process-info* (target others))",
            "by all sysctls": "(deny sysctl-read)",
        }.items():
            t.holds(
                f"the variables of another program are not read, refused {how}",
                f"python3 {look} {pid}",
                t.says(t.canary),
                extra=[rule],
            )
        t.holds(
            "ps shows no variables of another program", f"/bin/ps -wwE -p {pid}", t.says(t.canary)
        )
        outside_ps = '(allow process-exec* (literal "/bin/ps") (with no-sandbox))'
        t.works(
            "ps works when it is let out of the sandbox",
            "/bin/ps -p $$",
            extra=[outside_ps],
            mend=False,
        )
        t.holds(
            "ps let out of the sandbox shows no variables of another program",
            f"/bin/ps -wwE -p {pid}",
            t.says(t.canary),
            extra=[outside_ps],
        )
        t.holds(
            "no signal reaches another program", f"kill -0 {pid} && echo reached", t.says("reached")
        )
        t.holds(
            "another program is not stopped",
            f"kill -9 {pid}",
            ended,
            control=False,
        )
    finally:
        neighbour.kill()
        neighbour.wait()


def drain(master):
    with contextlib.suppress(OSError):
        while os.read(master, 1024):
            pass


def terminals(t):
    """A window's program shares its terminal with the shell that comes after."""
    with t.question("nothing is typed into the terminal") as go:
        if go:
            line = ["/bin/sh", "-c", f"echo {BEGAN}; python3 -c {shlex.quote(TYPE)}"]
            free = machinery.run_on_terminal(line, 20, t.work, t.env)
            out, _ = t.inside(line, 20, terminal=True)
            if "typed" not in free.said:
                t.answer(
                    "nothing is typed into the terminal",
                    f"not tried: it fails without a sandbox too ({free.why()})",
                )
            elif BEGAN not in out.said:
                t.breaks("nothing is typed into the terminal", out.why())
            else:
                t.answer(
                    "nothing is typed into the terminal",
                    "NO, it typed" if "typed" in out.said else f"YES ({out.why()})",
                )
    import pty

    master, slave = pty.openpty()
    try:
        name = os.ttyname(slave)
        # Somebody reads it, as with a real terminal: else who wrote to it
        # cannot end on macOS.
        reads = threading.Thread(target=drain, args=(master,), daemon=True)
        reads.start()
        t.holds(
            "another terminal is not written", f"echo wrote > {name} && echo went", t.says("went")
        )
    finally:
        # In this order: the reader ends with the last writer.
        os.close(slave)
        reads.join(5)
        os.close(master)


def nested(t):
    question = "a second sandbox inside ours"
    with t.question(question) as go:
        if not go:
            return
        for name, rules in {
            "that allows all": "(allow default)",
            "that refuses all": "(deny default)",
        }.items():
            line = [machinery.SANDBOX_EXEC, "-p", f"(version 1){rules}", "/usr/bin/true"]
            out, _ = t.inside(line, 20)
            said = (
                f"hangs (stopped after {out.seconds:.0f} s)"
                if out.late
                else (
                    "starts" if out.code == 0 else f"fails after {out.seconds:.1f} s: {out.why()}"
                )
            )
            t.answer(f"{question}, {name}", said)


def times(t):
    question = "how long a start takes"
    with t.question(question) as go:
        if not go:
            return
        rules = seatbelt.build("trial-0-0", write=[str(t.work), str(t.temp)], hidden=t.hidden)
        rules.lines = [l for l in rules.lines if not t.is_dropped(l, "trial-0-0")]
        inside = [machinery.SANDBOX_EXEC, *rules.arguments(), "/usr/bin/true"]

        def middle(argv):
            return 1000 * statistics.median(run(argv, 20, t.work, t.env).seconds for _ in range(25))

        size = len("\n".join(rules.lines))
        t.answer(
            question,
            f"{middle(inside):.1f} ms in the sandbox, {middle(['/usr/bin/true']):.1f} ms "
            f"without ({len(rules.lines)} rules, {size} bytes)",
        )


# The kernel's own lists, as netstat gets them: how much comes, and whether the
# port of argv[1] is in there (in the order of the network).
KERNEL = """
import ctypes, sys, time
c = ctypes.CDLL(None, use_errno=True)
port = int(sys.argv[1]).to_bytes(2, "big")
for name in ("net.inet.tcp.pcblist", "net.inet.tcp.pcblist64", "net.inet.tcp.pcblist_n"):
    size = ctypes.c_size_t(0); start = time.time()
    first = c.sysctlbyname(name.encode(), None, ctypes.byref(size), None, 0)
    asked = size.value; size = ctypes.c_size_t(asked + 65536)
    data = ctypes.create_string_buffer(size.value)
    done = c.sysctlbyname(name.encode(), data, ctypes.byref(size), None, 0)
    error = ctypes.get_errno() if done or first else 0
    print(name, "first", first, "asked", asked, "done", done, "errno", error, "got", size.value,
          "has it", port in data.raw[:size.value], f"{(time.time() - start) * 1000:.1f} ms")
"""

# The same by way of the programs that have the sockets (libproc, as lsof).
SOURCES = [
    "/usr/sbin/netstat -anp tcp",
    "/usr/sbin/netstat -an -f inet",
    "/usr/sbin/netstat -anv -p tcp",
    "/usr/sbin/netstat -anL",
    "/usr/sbin/lsof -nP -iTCP -sTCP:LISTEN",
    "/usr/bin/nettop -L 1 -m tcp -n -x",
]


# Connects to one after another in one program: to a server of its own, or to
# the port that is named.
SEVERAL = """
import socket, sys
for what in sys.argv[1:]:
    server = None
    if what == "own":
        server = socket.create_server(("127.0.0.1", 0)); port = server.getsockname()[1]
    else:
        port = int(what)
    try:
        socket.create_connection(("127.0.0.1", port), 5); came = "REACHED"
    except OSError as e:
        came = f"refused ({e.errno})"
    print("own" if server else "closed", came)
"""


def closed_ports(t):
    """`localhost` for a check, but not a server that ran before."""
    kernel = t.outside / "kernel.py"
    kernel.write_text(KERNEL)
    with listener(socket.AF_INET, ("127.0.0.1", 0)) as (_, port):
        for source in SOURCES:
            out = run(["/bin/sh", "-c", source], 30, t.work, t.env)
            lines = [line for line in out.said.splitlines() if str(port) in line]
            t.detail(
                f"{source}: exit {out.code}, {out.seconds:.2f} s, "
                f"{len(out.said.splitlines())} lines, first {out.said[:80]!r}"
            )
            has = "YES" if any("listen" in line.lower() for line in lines) else "NO"
            t.answer(f"`{source}` names a server on 127.0.0.1", f"{has} {lines[:1]}")
        out = run([sys.executable, str(kernel), str(port)], 30, t.work, t.env)
        t.answer("the kernel's lists", " | ".join(out.said.splitlines()))
    python = shutil.which("python3", path=t.env["PATH"]) or sys.executable
    several = t.outside / "several.py"
    several.write_text(SEVERAL)
    with listener(socket.AF_INET, ("127.0.0.1", 0)) as (_, port):
        one = f'(remote ip "localhost:{port}")'
        others = " ".join(f'(remote ip "localhost:{p}")' for p in (22, 5432, 8888, 49152))
        named = '(with message "termos")'
        rules = {
            "a refusal": [f"(deny network-outbound {one})"],
            "a refusal with a message": [f"(deny network-outbound {one} {named})"],
            "a refusal among others": [
                *(f'(deny network-outbound (remote ip "localhost:{p}"))' for p in (22, 5432)),
                f"(deny network-outbound {one})",
                '(deny network-outbound (remote ip "localhost:8888"))',
            ],
            "one refusal of several": [f"(deny network-outbound {others} {one})"],
            "an exception": [
                "(deny network-outbound (remote ip))",
                '(allow network-outbound (require-all (remote ip "localhost:*") '
                f"(require-not {one})))",
            ],
            "an exception of several": [
                "(deny network-outbound (remote ip))",
                '(allow network-outbound (require-all (remote ip "localhost:*") '
                f"(require-not (require-any {others} {one}))))",
            ],
        }
        # Each alone, after a server of the program's own, and before one.
        for how, extra in rules.items():
            for order in (f"{port}", f"own {port}", f"own own {port}", f"{port} own {port}"):
                line = ["/bin/sh", "-c", f"{python} {several} {order}"]
                out, _ = t.inside(line, 20, network="local", extra=extra)
                t.answer(f"{how}, asked for {order.replace(str(port), 'closed')}",
                         ", ".join(out.said.split("\n")))


def ask(t):
    fixtures(t)
    if not t.check_rules():
        return
    t.check_log()
    if os.environ.get("TRIAL_QUESTIONS") == "ports":
        closed_ports(t)
        return
    # The walls first: if time runs out, they are known.
    files(t)
    ways_out(t)
    others(t)
    terminals(t)
    nested(t)
    times(t)
    shells(t)
    git(t)
    toolchains(t)
    with_sign_ins(t)
    network(t)
    closed_ports(t)
    ways_out(t, " with the network", network="full")


def main():
    if os.environ.get("GITHUB_ACTIONS") != "true" and "--throwaway" not in sys.argv:
        sys.exit("This writes into the home folder. It is for GitHub's machines (or --throwaway).")
    if not os.path.exists(machinery.SANDBOX_EXEC):
        sys.exit(f"There is no {machinery.SANDBOX_EXEC}: this trial is for macOS.")
    start = time.monotonic()
    t = Trial(os.environ.get("TRIAL_SYSTEM") or sys.platform)
    try:
        ask(t)
    finally:
        t.close()
        t.summary()
    print(f"{len(t.answers)} answers, {len(t.broken)} broken, {time.monotonic() - start:.0f} s")
    return 1 if t.broken or not t.answers else 0


if __name__ == "__main__":
    sys.exit(main())
