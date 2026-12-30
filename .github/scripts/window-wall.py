# SPDX-License-Identifier: GPL-3.0-or-later
"""Which hosts the real agent CLIs ask for when their window starts, and whether
it starts at all behind TermOS's wall (D-171), on Linux, without an account.

Each CLI is started twice in a window of a TermOS server of its own, with
`sandbox = true`: with `network = "record"`, and with `"ask"` while nobody is
there to answer. All they get from the network is a stand-in for a company's
proxy on this computer. It writes down who is asked for and refuses, so nothing
of theirs, nor anything of ours, reaches a server.

For each window the log has: what its screen shows, the hosts at the proxy, what
TermOS wrote down (`termos agent hosts`), what was refused and what the user was
asked. It fails when a window does not start, or when TermOS did not write down
what the proxy saw.

With Codex, one of its commands runs as well, in Codex's own sandbox in a window
that is in TermOS's: `codex sandbox`, which asks no server for anything. With
the wall and without it, it has to start and to hold.

Usage: window-wall.py TERMOS WORK CLI… (claude, codex, gemini)
What each needs to get past its sign-in is made here, in a home folder of the
trial's own.
"""

import json
import os
import re
import shutil
import socket
import subprocess
import sys
import threading
import time

TERMOS, WORK, CLIS = os.path.abspath(sys.argv[1]), os.path.abspath(sys.argv[2]), sys.argv[3:]
# How long a window may take to draw itself, and how long it is watched then: a
# connection waits 10 seconds for the user.
STARTS, WATCHED = 60, 25

# What shows that it has started: its first screen, or its question about the
# folder or the sign-in. Not what TermOS says in the window.
DRAWN = {
    "claude": r"Claude\s*Code|trust|for\s+shortcuts|Select\s+login",
    "codex": r"OpenAI\s+Codex|[Tt]rust\s+the|hooks?\s+need|Sign\s+in",
    "gemini": r"Gemini|authenticate|[Tt]rust|Sign\s+in",
}


class Proxy:
    """Refuses everything, and keeps who was asked for."""

    def __init__(self):
        self.asked = []
        self.at = socket.create_server(("127.0.0.1", 0))
        threading.Thread(target=self.run, daemon=True).start()

    def run(self):
        while True:
            one = self.at.accept()[0]
            threading.Thread(target=self.one, args=(one,), daemon=True).start()

    def one(self, c):
        with c:
            head = b""
            while b"\r\n\r\n" not in head and len(head) < 65536:
                part = c.recv(4096)
                if not part:
                    return
                head += part
            words = head.split(b"\r\n")[0].decode("latin-1").split(" ")
            to = words[1] if len(words) > 1 else "?"
            # `host:443`, or `http://host/path`: only the host is of interest.
            self.asked.append(re.sub(r"^http://([^/]*).*", r"\1", to).removesuffix(":443"))
            c.sendall(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")


def unique(all_of_them):
    return sorted(set(all_of_them))


class Trial:
    def __init__(self, cli, network):
        self.cli, self.network, self.proxy = cli, network, Proxy()
        self.top = os.path.join(WORK, f"{cli}-{network}")
        shutil.rmtree(self.top, ignore_errors=True)
        self.home, self.project = os.path.join(self.top, "home"), os.path.join(self.top, "home/project")
        os.makedirs(self.project)
        proxy = f"http://127.0.0.1:{self.proxy.at.getsockname()[1]}"
        self.env = {k: v for k, v in os.environ.items()
                    if not k.startswith(("XDG_", "TERMOS", "CLAUDE", "ANTHROPIC", "CODEX", "GEMINI", "GITHUB_"))
                    # With it Gemini CLI takes nobody to be there, and ends.
                    and k != "CI"}
        self.env.update(HOME=self.home, SHELL="/bin/sh", TERM="xterm-256color")
        for name in ("http_proxy", "https_proxy", "all_proxy"):
            self.env[name] = self.env[name.upper()] = proxy
        for name in ("no_proxy", "NO_PROXY"):
            self.env[name] = ""
        run = os.path.join(self.top, "run")
        os.makedirs(run, mode=0o700)
        self.env["XDG_RUNTIME_DIR"] = run
        # Where TermOS has put the CLIs: read there, and nothing else of it.
        data = os.environ.get("XDG_DATA_HOME")
        if data:
            theirs, ours = os.path.join(data, "termos"), os.path.join(self.home, ".local/share/termos")
            os.makedirs(ours)
            for part in ("agents", "mise"):
                if os.path.isdir(os.path.join(theirs, part)):
                    os.symlink(os.path.join(theirs, part), os.path.join(ours, part))
        network = f'network = "{network}"' if network else ""
        self.write(".config/termos/config.toml", f"""
[tutorial]
show-on-first-run = false
[agents.skills]
install = false
[agents.hooks]
register = false
[agents.termos-mcp]
register = false
[agents.external.{cli}]
sandbox = true
{network}
""")
        self.signs_in()

    def write(self, name, text):
        path = os.path.join(self.home, name)
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, "w", encoding="utf-8") as f:
            f.write(text)

    def signs_in(self):
        """Nobody does. A key that is none, and no questions first."""
        if self.cli == "claude":
            self.write(".claude/settings.json", json.dumps({"env": {"ANTHROPIC_API_KEY": "fixture-key"}}))
            self.write(".claude.json", json.dumps({
                "hasCompletedOnboarding": True, "theme": "dark",
                "customApiKeyResponses": {"approved": ["fixture-key"], "rejected": []},
                "projects": {self.project: {"hasTrustDialogAccepted": True}}}))
        elif self.cli == "codex":
            self.write(".codex/config.toml", f"""model = "fixture-model"
model_provider = "fixture"
[model_providers.fixture]
name = "fixture"
base_url = "https://model.fixture.invalid/v1"
[projects.{json.dumps(self.project)}]
trust_level = "trusted"
""")
        elif self.cli == "gemini":
            self.write(".gemini/settings.json", json.dumps({"security": {"auth": {"selectedType": "gemini-api-key"}}}))
            self.write(".gemini/trustedFolders.json", json.dumps({self.project: "TRUST_FOLDER"}))
            self.env["GEMINI_API_KEY"] = "fixture-key"

    def termos(self, *args):
        done = subprocess.run([TERMOS, *args], env=self.env, cwd=self.project, text=True,
                              stdin=subprocess.DEVNULL, capture_output=True, timeout=60)
        return done.returncode, done.stdout + done.stderr

    def msg(self, method, **params):
        code, said = self.termos("msg", method, json.dumps(params))
        if code:
            raise RuntimeError(f"{method}: {said.strip()}")
        return json.loads(said)

    def screen(self, pane):
        try:
            lines = self.msg("pane.read", pane=pane, lines=200)["lines"]
        except (RuntimeError, KeyError) as e:
            return f"(its window is gone: {e})", True
        text = "\n".join(line.rstrip() for line in lines).strip()
        # TermOS keeps such a window open, so that its words can be read.
        return text, "ended at once" in text

    def look(self):
        code, said = self.termos("new", "-d")
        if code:
            raise RuntimeError(f"no server: {said}")
        pane = self.msg("pane.open", argv=[TERMOS, "agent", "external", self.cli],
                        cwd=self.project, keep=True)["pane"]
        began, drawn, gone, text = time.monotonic(), None, False, ""
        while time.monotonic() - began < STARTS and not gone and drawn is None:
            time.sleep(0.5)
            text, gone = self.screen(pane)
            theirs = "\n".join(l for l in text.splitlines() if not l.startswith("termos:"))
            if re.search(DRAWN[self.cli], theirs):
                drawn = time.monotonic() - began
        if drawn is not None:
            time.sleep(WATCHED)
            text, gone = self.screen(pane)
        # What it asks right now, of all sessions.
        asks = [r for r in self.msg("agents.list") if r.get("asks")]
        self.termos("kill-server")
        return drawn, gone, text, asks

    def log(self, words):
        """The lines of TermOS's logs with these words, without the time."""
        folder, out = os.path.join(self.home, ".local/state/termos/log"), []
        for name in sorted(os.listdir(folder)) if os.path.isdir(folder) else []:
            with open(os.path.join(folder, name), encoding="utf-8", errors="replace") as f:
                out += [line.rstrip()[28:] for line in f if re.search(words, line)]
        return out


def one(cli, network):
    print(f"::group::{cli}, network = \"{network}\"", flush=True)
    wrong = []
    try:
        t = Trial(cli, network)
        drawn, gone, text, asks = t.look()
        proxied = unique(t.proxy.asked)
        print("--- its screen:")
        print(text[-6000:])
        print("---")
        if drawn is None or gone:
            wrong.append("its window does not start" if drawn is None else "its window started and ended")
        else:
            print(f"It started after {drawn:.1f} s.")
        print("Hosts at the proxy:", ", ".join(proxied) or "none")
        _, hosts = t.termos("agent", "hosts")
        print(hosts.strip())
        for line in t.log(r"refused |wants to reach|WARN|ERROR"):
            print("log:", line)
        if network == "ask":
            print("Asks the user now:", json.dumps(asks))
        else:
            missing = [h for h in proxied if h not in hosts]
            if missing:
                wrong.append("TermOS did not write down " + ", ".join(missing))
    except (OSError, RuntimeError, subprocess.SubprocessError, ValueError) as e:
        wrong.append(f"the trial itself failed: {e}")
    print("::endgroup::")
    for w in wrong:
        print(f"::error title={cli}, network = {network}::{w}")
    print(f"{cli:<8} {network:<8} {'; '.join(wrong) or 'started'}", flush=True)
    return not wrong


def commands(network):
    """A command in Codex's sandbox writes in the project, and not in Codex's own
    folder, where TermOS's sandbox alone would let it."""
    t = Trial("codex", network)
    theirs = os.path.join(t.home, ".codex/made")
    code, said = t.termos("agent", "external", "codex", "-c", 'sandbox_mode="workspace-write"', "sandbox", "--",
                          "sh", "-c", f"echo x > made; echo x > '{theirs}'; echo ran")
    did = os.path.exists(os.path.join(t.project, "made"))
    held = not os.path.exists(theirs)
    print(f"::group::codex, a command, network = {network!r}\n{said.strip()}\n(status {code})\n::endgroup::")
    wrong = [w for w, right in (("did not run", did and "ran" in said), ("was not held", held)) if not right]
    for w in wrong:
        print(f"::error title=codex, network = {network!r}::a command in its own sandbox {w}")
    print(f"codex    command  {'; '.join(wrong) or 'ran, and was held'}", flush=True)
    return not wrong


results = [one(cli, network) for cli in CLIS for network in ("record", "ask")]
if "codex" in CLIS:
    results += [commands(network) for network in ("", "ask")]
sys.exit(0 if all(results) else 1)
