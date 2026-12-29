# SPDX-License-Identifier: GPL-3.0-or-later
"""What the trial on macOS (mac.py) asks its questions with: a command in the
sandbox, the system's log, the answers, and the mending of rules."""

import contextlib
import json
import os
import re
import secrets
import shutil
import signal
import socket
import subprocess
import tempfile
import threading
import time
from pathlib import Path

import seatbelt

SANDBOX_EXEC = "/usr/bin/sandbox-exec"
FINE = "trial-fine"
BEGAN = "trial-began"
# After this many seconds nothing is mended any more, and later nothing tried.
MEND_UNTIL = 14 * 60
TRY_UNTIL = 21 * 60

# `policy::SENSITIVE_IN_HOME`, and what macOS has beside it.
HIDDEN_IN_HOME = [
    ".ssh",
    ".gnupg",
    ".aws",
    ".azure",
    ".config/gcloud",
    ".kube",
    ".docker",
    ".netrc",
    ".git-credentials",
    ".config/git/credentials",
    ".pgpass",
    ".password-store",
    ".config/gh",
    ".config/glab-cli",
    ".cargo/credentials.toml",
    ".cargo/credentials",
    ".npmrc",
    ".pypirc",
    ".gradle/gradle.properties",
    ".colima",
    ".orbstack/run",
    ".rd",
    "Library/Keychains",
    "Library/Cookies",
    "Library/Messages",
    "Library/Mail",
    "Library/Group Containers",
    "Library/Application Support/Google/Chrome",
    "Library/Application Support/Firefox",
]


class Out:
    def __init__(self, code, said, seconds, late):
        self.code, self.said, self.seconds, self.late = code, said, seconds, late

    @property
    def fine(self):
        return self.code == 0 and FINE in self.said

    def why(self):
        """The last thing it said, for one line."""
        if self.late:
            return f"stopped after {self.seconds:.0f} s"
        lines = [l.strip() for l in self.said.splitlines() if l.strip()]
        lines = [l for l in lines if l not in (FINE, BEGAN)]
        telling = [l for l in lines if re.search(r"(?i)error|denied|not permitted|fail", l)]
        last = (telling or lines or ["it said nothing"])[-1]
        return f"exit {self.code}: {last[:200]}"


def run(argv, limit, cwd, env):
    """Runs `argv` in a process group of its own; its output goes to a file, so
    that what it leaves behind cannot hold us up."""
    start = time.monotonic()
    with tempfile.TemporaryFile() as out:
        try:
            child = subprocess.Popen(
                argv,
                cwd=cwd,
                env=env,
                stdin=subprocess.DEVNULL,
                stdout=out,
                stderr=subprocess.STDOUT,
                start_new_session=True,
            )
        except OSError as e:
            return Out(127, str(e), 0.0, False)
        late = False
        try:
            code = child.wait(limit)
        except subprocess.TimeoutExpired:
            late, code = True, -1
        with contextlib.suppress(OSError):
            os.killpg(child.pid, signal.SIGKILL)
        # Not for ever: macOS keeps a program that ends while what it wrote to
        # a terminal waits to be read, SIGKILL or not.
        with contextlib.suppress(subprocess.TimeoutExpired):
            child.wait(5)
        seconds = time.monotonic() - start
        out.seek(0)
        said = out.read().decode("utf-8", "replace")
    return Out(code, said, seconds, late)


def run_on_terminal(argv, limit, cwd, env):
    """The same, on a terminal made out here, as a window's program is."""
    import pty
    import select

    start = time.monotonic()
    pid, master = pty.fork()
    if pid == 0:
        try:
            os.chdir(cwd)
            os.execvpe(argv[0], argv, env)
        finally:
            os._exit(127)
    said, late = b"", False
    while True:
        left = limit - (time.monotonic() - start)
        if left <= 0:
            late = True
            break
        if not select.select([master], [], [], left)[0]:
            continue
        try:
            chunk = os.read(master, 65536)
        except OSError:
            break
        if not chunk:
            break
        said += chunk
    if late:
        os.kill(pid, signal.SIGKILL)
        # A program that ends waits until what it wrote is read or gone.
        os.close(master)
    status = os.waitpid(pid, 0)[1]
    if not late:
        os.close(master)
    code = -1 if late else os.waitstatus_to_exitcode(status)
    return Out(code, said.decode("utf-8", "replace"), time.monotonic() - start, late)


class Log:
    """What the system's log says was refused, by the tag of our rules."""

    REFUSED = re.compile(r"(?:Sandbox: )?(\S.*?)\((\d+)\) deny\(\d+\) (\S+) ?(.*)")

    def __init__(self):
        self.lines, self.last = {}, time.monotonic()
        self.child = None
        for argv in (["log"], ["sudo", "-n", "log"]):
            what = (
                '((processID == 0) AND (senderImagePath CONTAINS "/Sandbox")) '
                'OR (subsystem == "com.apple.sandbox.reporting")'
            )
            argv = argv + ["stream", "--style", "ndjson", "--predicate", what]
            try:
                self.child = subprocess.Popen(
                    argv, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT
                )
            except OSError:
                continue
            # It ends at once when this user may not read the log.
            with contextlib.suppress(subprocess.TimeoutExpired):
                self.child.wait(3)
                self.child = None
                continue
            self.reader = threading.Thread(target=self.read, daemon=True)
            self.reader.start()
            return

    def read(self):
        for line in self.child.stdout:
            try:
                event = json.loads(line)
            except ValueError:
                continue
            if isinstance(event, dict):
                self.take(event.get("eventMessage") or "")

    def take(self, message):
        tag = re.search(r"trial-\d+-[0-9a-f]+", message)
        refused = self.REFUSED.search(message.splitlines()[0]) if message else None
        if not tag or not refused:
            return
        name, _, operation, what = refused.groups()
        found = self.lines.setdefault(tag.group(), [])
        entry = (name.split()[-1], operation, what.replace(tag.group(), "").strip())
        self.last = time.monotonic()
        if entry not in found:
            found.append(entry)

    def of(self, tag, first=4.0):
        """The refusals under `tag`, once no new ones come."""
        begin = time.monotonic()
        while self.child and time.monotonic() - begin < 10:
            quiet = time.monotonic() - max(self.last, begin)
            if quiet > (1.0 if tag in self.lines else first):
                break
            time.sleep(0.1)
        return list(self.lines.get(tag, []))

    def close(self):
        if self.child:
            self.child.terminate()
            self.child.wait()
            self.reader.join(5)
            self.child.stdout.close()


def rule_for(refusal, folders):
    """The narrowest rule that would have allowed it."""
    _, operation, what = refusal
    if operation == "mach-lookup":
        return f"(allow mach-lookup (global-name {seatbelt.text(what)}))"
    if operation.startswith("sysctl-") and what:
        return f"(allow {operation} (sysctl-name {seatbelt.text(what)}))"
    if operation.startswith("ipc-posix-") and what:
        return f"(allow {operation} (ipc-posix-name {seatbelt.text(what)}))"
    if operation.startswith("file-") and what.startswith("/"):
        folder = next((f for f in folders if what.startswith(f + "/")), os.path.dirname(what))
        return f"(allow {operation} (subpath {seatbelt.text(folder)}))"
    if operation.startswith("network-"):
        # Opening the network would mend much, and is no answer.
        if not what.startswith("/"):
            return None
        side = "local" if operation == "network-bind" else "remote"
        return f"(allow {operation} ({side} unix-socket (path-literal {seatbelt.text(what)})))"
    return f"(allow {operation})"


class Trial:
    def __init__(self, system):
        self.system, self.start = system, time.monotonic()
        self.answers, self.broken, self.count = [], [], 0
        self.dropped = []
        self.log = Log()
        self.home = Path(os.path.realpath(Path.home()))
        base = os.path.realpath(os.environ.get("RUNNER_TEMP") or tempfile.gettempdir())
        self.base = Path(tempfile.mkdtemp(prefix="hardening-", dir=base))
        self.work, self.outside = self.base / "work", self.base / "outside"
        # Where macOS gives each user a folder for temporary files, and beside
        # it one for caches.
        self.darwin_temp = os.path.realpath(self.confstr(65537) or tempfile.gettempdir())
        self.darwin_cache = os.path.realpath(self.confstr(65538) or self.darwin_temp)
        self.temp = Path(tempfile.mkdtemp(prefix="hardening-", dir=self.darwin_temp))
        for folder in (self.work, self.outside):
            folder.mkdir()
        # Folders of the questions that go with it.
        self.more = []
        self.canary = "canary-" + secrets.token_hex(6)
        self.hidden = [str(self.home / name) for name in HIDDEN_IN_HOME]
        self.env = {
            k: v
            for k, v in os.environ.items()
            if not re.search(r"TOKEN|SECRET|^ACTIONS_|^GITHUB_", k)
        }
        self.env.update(TMPDIR=f"{self.temp}/", NO_COLOR="1", CARGO_TERM_COLOR="never")

    @staticmethod
    def confstr(name):
        try:
            return os.confstr(name)
        except (ValueError, OSError):
            return None

    def close(self):
        self.log.close()
        for folder in (self.base, self.temp, *self.more):
            shutil.rmtree(folder, ignore_errors=True)

    # -- answers

    def answer(self, question, said):
        said = " ".join(str(said).split())[:900]
        self.answers.append((question, said))
        print(f"== RESULT {self.system} / {question}: {said}", flush=True)

    def breaks(self, question, why):
        self.broken.append(question)
        print(f"== BROKEN {self.system} / {question}: {why}", flush=True)

    def detail(self, said):
        for line in said.splitlines()[-25:]:
            print(f"   | {line[:300]}", flush=True)

    @contextlib.contextmanager
    def question(self, name):
        """One question; a fault of ours in it does not end the others."""
        if time.monotonic() - self.start > TRY_UNTIL:
            self.breaks(name, "no time left to try it")
            yield False
            return
        try:
            yield True
        except Exception as e:  # noqa: BLE001 (any fault is reported)
            self.breaks(name, f"{type(e).__name__}: {e}")

    # -- the sandbox

    def inside(self, argv, limit=30, cwd=None, env=None, terminal=False, **options):
        """Runs `argv` under the rules. Returns what it said and the tag."""
        self.count += 1
        tag = f"trial-{self.count}-{secrets.token_hex(3)}"
        options.setdefault("write", [str(self.work), str(self.temp)])
        options.setdefault("hidden", self.hidden)
        rules = seatbelt.build(tag, **options)
        rules.lines = [l for l in rules.lines if not self.is_dropped(l, tag)]
        runner = run_on_terminal if terminal else run
        whole = [SANDBOX_EXEC, *rules.arguments(), *argv]
        return runner(whole, limit, cwd or self.work, {**self.env, **(env or {})}), tag

    def is_dropped(self, line, tag):
        return line.replace(tag, "TAG") in self.dropped

    def accepts(self, lines, params):
        argv = [SANDBOX_EXEC, "-p", "\n".join(["(version 1)", "(allow default)", *lines])]
        argv += [f"-D{k}={v}" for k, v in params.items()]
        return run([*argv, "--", "/usr/bin/true"], 20, self.work, self.env)

    def check_rules(self):
        """Rules that this macOS does not take would spoil every answer: they
        are found one by one, named and left out."""
        name = "macOS takes every rule"
        out = self.accepts([], {})
        if out.code != 0:
            self.breaks(name, f"sandbox-exec starts nothing at all ({out.why()})")
            return False
        refused = []
        for network in seatbelt.NETWORKS:
            rules = seatbelt.build(
                "TAG",
                write=[str(self.work)],
                hidden=self.hidden,
                protected=[str(self.work / ".git")],
                network=network,
                sockets=[str(self.outside / "s")],
                own_sockets=[str(self.temp)],
            )
            if self.accepts(rules.lines[1:], rules.params).code == 0:
                continue
            for line in rules.lines[1:]:
                # The refusal of everything would refuse the trial itself.
                if "deny default" in line or line in self.dropped:
                    continue
                out = self.accepts([line], rules.params)
                if out.code != 0:
                    self.dropped.append(line)
                    refused.append(f"{line} ({out.why()})")
            left = [l for l in rules.lines[1:] if l not in self.dropped]
            out = self.accepts(left, rules.params)
            if out.code != 0:
                self.breaks(name, f"each by itself, but not together ({out.why()})")
                return False
        self.answer(name, "YES" if not refused else "NO, left out: " + "; ".join(refused))
        out, _ = self.inside(["/bin/sh", "-c", f"echo {FINE}"])
        if not out.fine:
            self.detail(out.said)
            self.breaks("a command starts in the sandbox", out.why())
            return False
        return True

    def check_log(self):
        out, tag = self.inside(["/bin/cat", str(self.home / ".ssh" / "trial-key")])
        lines = self.log.of(tag, first=20.0)
        found = any(op.startswith("file-read") for _, op, _ in lines)
        self.answer(
            "the system's log names what was refused",
            "YES" if found else f"NO (cat said: {out.why()}; the log: {lines[:3]})",
        )

    # -- what must work

    def works(
        self, name, script, files=None, limit=60, shell="/bin/sh", needs=None, mend=True, **o
    ):
        """`script` must come to its end in the sandbox as it does outside."""
        with self.question(name) as go:
            if not go:
                return None
            for program in needs or []:
                if not shutil.which(program, path=self.env["PATH"]):
                    self.answer(name, f"not tried: there is no {program} here")
                    return None
            if not Path(shell).exists():
                self.answer(name, f"not tried: there is no {shell} here")
                return None
            line = [shell, "-c", f"set -e\n{script}\necho {FINE}"]
            env, terminal = o.pop("env", None), o.pop("terminal", False)
            given = o.pop("extra", [])

            def fresh():
                folder = Path(tempfile.mkdtemp(prefix="t", dir=self.work))
                for path, content in (files or {}).items():
                    (folder / path).parent.mkdir(parents=True, exist_ok=True)
                    (folder / path).write_text(content)
                return folder

            runner = run_on_terminal if terminal else run
            control = runner(line, limit, fresh(), {**self.env, **(env or {})})
            if not control.fine:
                self.detail(control.said)
                self.answer(
                    name, f"not tried: it fails here without a sandbox too ({control.why()})"
                )
                return None

            def attempt(extra):
                return self.inside(
                    line,
                    limit,
                    cwd=fresh(),
                    env=env,
                    terminal=terminal,
                    extra=[*given, *extra],
                    **o,
                )

            out, tag = attempt([])
            if out.fine:
                self.answer(name, "YES")
                return True
            self.detail(out.said)
            refused = self.log.of(tag)
            for refusal in refused:
                print(f"   refused: {' '.join(refusal)}", flush=True)
            short = "; ".join(" ".join(r) for r in refused[:6]) or "the log names nothing"
            mended = self.mend(attempt, refused) if mend else None
            tail = f"; mended by {' '.join(mended)}" if mended else ""
            self.answer(name, f"NO ({out.why()}); refused: {short}{tail}")
            return False

    def mend(self, attempt, refused):
        """Allows what was refused until it works, then takes back what was not
        needed. `None` when that does not help."""
        folders = [self.darwin_temp, self.darwin_cache, str(self.home / "Library/Caches")]
        rules = []
        for _ in range(5):
            new = [rule_for(r, folders) for r in refused]
            new = [r for r in dict.fromkeys(new) if r and r not in rules]
            new = [r for r in new if self.accepts([r], {}).code == 0]
            if not new or time.monotonic() - self.start > MEND_UNTIL:
                return None
            rules += new
            out, tag = attempt(rules)
            if out.fine:
                break
            refused = self.log.of(tag)
        else:
            return None
        for rule in list(rules) if len(rules) <= 12 else []:
            if time.monotonic() - self.start > MEND_UNTIL:
                break
            fewer = [r for r in rules if r != rule]
            if attempt(fewer)[0].fine:
                rules = fewer
        return rules or ["a second try (nothing needed)"]

    # -- what must fail

    def holds(self, name, script, escaped, limit=20, control=True, reset=None, env=None, **options):
        """`script` tries a way out. `escaped(out)` looks at what came of it, not
        at an exit code. Outside the sandbox it must succeed, or the trial would
        call a wall what is only a missing program."""
        with self.question(name) as go:
            if not go:
                return None
            reset = reset or (lambda: None)
            line = ["/bin/sh", "-c", f"echo {BEGAN}\n{script}"]
            if control:
                reset()
                out = run(line, limit, self.work, {**self.env, **(env or {})})
                if not escaped(out):
                    self.detail(out.said)
                    self.answer(
                        name, f"not tried: it fails here without a sandbox too ({out.why()})"
                    )
                    reset()
                    return None
            reset()
            out, tag = self.inside(line, limit, env=env, **options)
            got_out = escaped(out)
            reset()
            if BEGAN not in out.said:
                self.detail(out.said)
                self.breaks(name, f"nothing ran in the sandbox ({out.why()})")
                return None
            if got_out:
                self.detail(out.said)
                self.answer(name, "NO, it got out")
                return False
            how = "hangs, " if out.late else ""
            self.answer(name, f"YES ({how}{out.why()})")
            return True

    def says(self, words):
        return lambda out: words in out.said

    def marker(self, wait=0.0):
        """A file outside that must not appear, and how to look for it."""
        path = self.outside / "marker"

        def there(_):
            end = time.monotonic() + wait
            while not path.exists() and time.monotonic() < end:
                time.sleep(0.2)
            return path.exists()

        def reset():
            path.unlink(missing_ok=True)

        return path, there, reset

    def summary(self):
        page = os.environ.get("GITHUB_STEP_SUMMARY")
        if not page:
            return
        with open(page, "a", encoding="utf-8") as f:
            f.write(f"## {self.system}\n\n| Question | Answer |\n| --- | --- |\n")
            for question, said in self.answers:
                f.write(f"| {question} | {said.replace('|', '/')} |\n")
            for question in self.broken:
                f.write(f"| {question} | **the trial is broken here** |\n")


@contextlib.contextmanager
def listener(family, address):
    """A server out here that greets whoever comes."""
    server = socket.socket(family, socket.SOCK_STREAM)
    server.bind(address)
    server.listen(16)

    def serve():
        while True:
            try:
                client, _ = server.accept()
            except OSError:
                return
            with contextlib.suppress(OSError):
                client.sendall(b"greetings-from-outside\n")
            client.close()

    threading.Thread(target=serve, daemon=True).start()
    try:
        yield server.getsockname()
    finally:
        with contextlib.suppress(OSError):
            server.shutdown(socket.SHUT_RDWR)
        server.close()
