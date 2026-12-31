# SPDX-License-Identifier: GPL-3.0-or-later
"""How the real Claude Code and Codex behave on a live connection (M12e, D-176):
what a message does that comes while they work, how they ask for permission and
how long they wait for the answer, what an interrupt leaves, how a session is gone
on with. Against a stand-in model on this computer (`model.py`); nobody signs in.

Every answer is a line `== RESULT program / question: text`; below it stands all
that was said. A program that behaves otherwise than hoped is an answer too. Only a
trial that is broken itself ends with an error (`== BROKEN`).

Usage: live.py PROGRAM claude|codex WORK [CASE…]
"""

import concurrent.futures
import json
import os
import queue
import shutil
import signal
import subprocess
import sys
import threading
import time

from model import Model, texts

HERE = os.path.dirname(os.path.abspath(__file__))
PY = "python" if os.name == "nt" else "python3"
SLOW = 60


class Case:
    def __init__(self, name, work, script):
        self.name, self.lines, self.results = name, [], []
        self.top = os.path.join(work, name)
        shutil.rmtree(self.top, ignore_errors=True)
        self.home, self.project = os.path.join(self.top, "home"), os.path.join(self.top, "project")
        os.makedirs(self.home)
        os.makedirs(self.project)
        subprocess.run(["git", "init", "-q", self.project], check=True)
        with open(os.path.join(self.project, "wait.py"), "w", encoding="utf-8") as f:
            f.write("import sys, time\ntime.sleep(float(sys.argv[1]))\n"
                    "open('waited', 'a').write('x')\nprint('waited', sys.argv[1])\n")
        self.model, self.child, self.began = Model(script), None, time.monotonic()
        self.got = queue.Queue()

    def at(self):
        return f"{time.monotonic() - self.began:6.1f}"

    def say(self, mark, text):
        self.lines.append(f"{self.at()} {mark} {text}")

    def result(self, question, answer):
        self.results.append(f"== RESULT {self.name} / {question}: {answer}")

    def start(self, argv, env):
        keep = {k: v for k, v in os.environ.items()
                if not k.startswith(("CLAUDE", "ANTHROPIC", "CODEX", "OPENAI", "GITHUB_", "XDG_"))}
        keep.update(HOME=self.home, USERPROFILE=self.home, **env)
        self.say("$", " ".join(argv[1:]))
        flags = {"creationflags": subprocess.CREATE_NEW_PROCESS_GROUP} if os.name == "nt" else {"start_new_session": True}
        self.child = child = subprocess.Popen(
            argv, cwd=self.project, env=keep, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=subprocess.PIPE, text=True, encoding="utf-8", errors="replace", bufsize=1, **flags)
        got = self.got = queue.Queue()

        def read(stream, mark):
            for line in stream:
                line = line.rstrip()
                self.say(mark, line)
                if mark == "<":
                    try:
                        got.put(json.loads(line))
                    except ValueError:
                        got.put({"type": "text", "text": line})
            if mark == "<":
                got.put(None)

        for stream, mark in ((child.stdout, "<"), (child.stderr, "!")):
            threading.Thread(target=read, args=(stream, mark), daemon=True).start()

    def send(self, value):
        self.say(">", json.dumps(value))
        try:
            self.child.stdin.write(json.dumps(value) + "\n")
            self.child.stdin.flush()
        except OSError as e:
            self.say("#", f"its input is closed: {e}")

    def until(self, right, limit=SLOW, on=None):
        """The first event that is right, or None: the time or the program is
        over. `on` sees the others on the way."""
        end = time.monotonic() + limit
        while (left := end - time.monotonic()) > 0:
            try:
                e = self.got.get(timeout=left)
            except queue.Empty:
                break
            if e is None:
                self.got.put(None)
                break
            if right(e):
                return e
            if on:
                on(e)
        self.say("#", "did not come")
        return None

    def close(self, limit=30):
        """Closes its input; how long it takes to end, and its status."""
        began = time.monotonic()
        try:
            self.child.stdin.close()
        except OSError:
            pass
        try:
            status = self.child.wait(limit)
            return f"ends {time.monotonic() - began:.1f} s after its input, status {status}"
        except subprocess.TimeoutExpired:
            return f"still there {limit} s after its input ended"

    def end(self):
        if self.child and self.child.poll() is None:
            if os.name == "nt":
                subprocess.run(["taskkill", "/T", "/F", "/PID", str(self.child.pid)], capture_output=True)
            else:
                try:
                    os.killpg(self.child.pid, signal.SIGKILL)
                except OSError:
                    pass
            self.child.wait(10)

    def waited(self):
        """How often a slow command came to its end."""
        try:
            with open(os.path.join(self.project, "waited"), encoding="utf-8") as f:
                return len(f.read())
        except OSError:
            return 0

    def report(self):
        out = [*self.results, f"::group::{self.name}: all of it"]
        out += [line[:20000] for line in self.lines[:400]]
        out.append("--- at the model:")
        for at, tools, said in self.model.requests():
            if tools is None:
                out.append(f"{at:6.1f} {said}")
                continue
            last = [" | ".join(texts(m)) or json.dumps(m) for m in said[-4:]]
            out.append(f"{at:6.1f} {len(said)} messages, {len(tools)} tools; the last: " + " /// ".join(t[-300:] for t in last))
        out.append("::endgroup::")
        return "\n".join(out)


def wait(seconds):
    return f"{PY} wait.py {seconds}"


# --- Claude Code -------------------------------------------------------------

def message(text, **more):
    return {"type": "user", "message": {"role": "user", "content": text}, "parent_tool_use_id": None, **more}


def claude(c, program, *more, allowed=("Bash(python:*)", "Bash(python3:*)"), live=True):
    argv = [program, "-p", "--output-format", "stream-json", "--verbose", "--setting-sources", "user"]
    if live:
        argv += ["--input-format", "stream-json", "--replay-user-messages"]
    argv += [*more, "--permission-mode", "acceptEdits"]
    if allowed:
        argv += ["--allowedTools", *allowed]
    c.start(argv, {
        "ANTHROPIC_BASE_URL": f"http://127.0.0.1:{c.model.port}", "ANTHROPIC_API_KEY": "fixture-key",
        "CLAUDE_CONFIG_DIR": os.path.join(c.home, ".claude"),
        "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1", "DISABLE_AUTOUPDATER": "1"})


def is_result(e):
    return e.get("type") == "result"


def uses(e):
    content = (e.get("message") or {}).get("content")
    return e.get("type") == "assistant" and isinstance(content, list) and any(b.get("type") == "tool_use" for b in content)


def short(e):
    if e is None:
        return "nothing"
    return f"{e.get('subtype')} error={e.get('is_error')} turns={e.get('num_turns')} {str(e.get('result'))[:80]!r} {e.get('errors') or ''}"


def asker(c, answer, delay=0):
    config = os.path.join(c.top, "ask.json")
    with open(config, "w", encoding="utf-8") as f:
        json.dump({"mcpServers": {"trial": {"command": sys.executable, "args": [os.path.join(HERE, "ask.py")], "env": {
            "ASK_LOG": os.path.join(c.top, "ask.log"), "ASK_ANSWER": json.dumps(answer), "ASK_DELAY": str(delay)}}}}, f)
    return ["--mcp-config", config, "--permission-prompt-tool", "mcp__trial__ask"]


def asked(c):
    try:
        with open(os.path.join(c.top, "ask.log"), encoding="utf-8") as f:
            return [json.loads(line) for line in f]
    except OSError:
        return []


def results_until_quiet(c, first=SLOW, then=15):
    all_of_them = []
    while (r := c.until(is_result, first if not all_of_them else then)) is not None:
        all_of_them.append(r)
    return all_of_them


def c_turns(c, program):
    claude(c, program)
    c.send(message("the first message"))
    one = c.until(is_result)
    c.result("the first message is answered", short(one))
    c.send(message("the second message"))
    two = c.until(is_result)
    c.result("a second one in the same process", short(two))
    c.result("the same session", one and two and one.get("session_id") == two.get("session_id"))
    c.result("cost of each", [r and r.get("total_cost_usd") for r in (one, two)])
    c.result("tokens of each", [r and (r.get("usage") or {}).get("input_tokens") for r in (one, two)])
    c.result("its end", c.close())


def steering(priority):
    def run(c, program):
        claude(c, program)
        c.send(message("begin"))
        c.until(uses)
        time.sleep(1.5)
        more = {"priority": priority, "uuid": "11111111-2222-4333-8444-555555555555"} if priority else {}
        if priority == "now-human":
            more.update(priority="now", origin={"kind": "human"})
        c.send(message("STEER to the left", **more))
        sent = time.monotonic()
        all_of_them = results_until_quiet(c)
        c.result("the model sees it in request", c.model.saw("STEER"))
        c.result("when", [f"{at:.1f}" for at, tools, _ in c.model.requests() if tools is not None])
        c.result("results", [short(r) for r in all_of_them])
        c.result("the command went on to its end", c.waited())
        c.say("#", f"sent {sent - c.began:.1f}")
        c.result("its end", c.close())
    return run


def c_steer_text(c, program):
    claude(c, program)
    c.send(message("begin"))
    c.until(lambda e: e.get("subtype") == "init")
    time.sleep(3)
    c.send(message("STEER while it speaks"))
    c.result("results", [short(r) for r in results_until_quiet(c)])
    c.result("the model sees it in request", c.model.saw("STEER"))
    c.result("its end", c.close())


def asking(answer, delay=0, limit=SLOW, more=()):
    def run(c, program):
        claude(c, program, *asker(c, answer, delay), *more, allowed=())
        c.send(message("begin"))
        r = c.until(is_result, limit + delay)
        got = asked(c)
        c.result("it is asked", [json.dumps(g["asked"])[:900] for g in got if "asked" in g])
        c.result("tools offered", ["AskUserQuestion" in (t or []) for _, t, _ in c.model.requests()][:1])
        c.result("the result", short(r))
        c.result("denied", r and r.get("permission_denials"))
        c.result("the command ran", c.waited())
        c.result("notifications to the server", [g["notification"].get("method") for g in got if "notification" in g])
        c.result("its end", c.close())
    return run


def c_no_asker(c, program):
    claude(c, program, allowed=())
    c.send(message("begin"))
    r = c.until(is_result)
    c.result("the result", short(r))
    c.result("denied", r and r.get("permission_denials"))
    c.result("tools offered", ["AskUserQuestion" in (t or []) for _, t, _ in c.model.requests()][:1])
    c.result("its end", c.close())


def interrupting(how, answer=None):
    def run(c, program):
        more = asker(c, answer, 40) if answer else []
        claude(c, program, *more, **({"allowed": ()} if answer else {}))
        c.send(message("begin"))
        c.until(uses)
        time.sleep(2)
        if how == "request":
            c.send({"type": "control_request", "request_id": "r-1", "request": {"subtype": "interrupt"}})
            c.result("it answers", c.until(lambda e: e.get("type") == "control_response", 15))
            r = c.until(is_result, 20)
        else:
            c.child.send_signal(signal.SIGINT)
            r = c.until(is_result, 20)
        c.result("the result", short(r))
        c.result("the command went on to its end", c.waited())
        c.result("the process", "is there" if c.child.poll() is None else f"ended, {c.child.poll()}")
        c.send(message("and now something else"))
        c.result("after it", short(c.until(is_result, 25)))
        c.result("its end", c.close())
    return run


def c_resume(c, program):
    claude(c, program, live=False)
    c.child.stdin.write("remember BLUE")
    c.child.stdin.close()
    one = c.until(is_result)
    c.child.wait(30)
    claude(c, program, "--resume", (one or {}).get("session_id", "none"))
    c.send(message("which colour"))
    two = c.until(is_result)
    c.result("a live one goes on with one that was not", short(two))
    c.result("the model still sees the first message", any("BLUE" in t for t in texts(c.model.requests()[-1][2] if c.model.requests() else [])))
    c.result("the same session", one and two and one.get("session_id") == two.get("session_id"))
    c.result("cost of each", [r and r.get("total_cost_usd") for r in (one, two)])
    c.result("its end", c.close())
    claude(c, program, "--resume", "00000000-0000-4000-8000-000000000000")
    c.send(message("which colour"))
    c.result("a session that is not there", short(c.until(is_result)))


def c_closed(c, program):
    claude(c, program)
    c.send(message("begin"))
    c.until(uses)
    c.result("its input ends in the middle of a turn", c.close(60))
    c.result("the result", short(c.until(is_result, 5)))
    c.result("the command went on to its end", c.waited())


def c_background(c, program):
    claude(c, program)
    c.send(message("begin"))
    r = c.until(is_result)
    c.result("the first result", short(r))
    c.result("other results by themselves", [short(r) for r in results_until_quiet(c, 25)])
    c.result("the command went on to its end", c.waited())
    c.result("its end", c.close())


def c_background_closed(c, program):
    claude(c, program)
    c.send(message("begin"))
    c.result("the first result", short(c.until(is_result)))
    c.result("its end", c.close(60))
    c.result("the command went on to its end", c.waited())


def c_limit(c, program):
    claude(c, program)
    c.send(message("begin"))
    r = c.until(is_result, 100)
    c.result("the result", json.dumps(r)[:700])
    c.result("its end", c.close())


def c_wrong(c, program):
    claude(c, program)
    c.say(">", "not JSON")
    c.child.stdin.write("not JSON\n")
    c.child.stdin.flush()
    c.until(is_result, 10)
    c.result("a line that is no JSON", "is there" if c.child.poll() is None else f"ended, {c.child.poll()}")


ALLOW, PLAIN = {"behavior": "allow", "updatedInput": "$input"}, {"behavior": "allow"}
DENY = {"behavior": "deny", "message": "The user did not answer. Go on without it."}
SAYS = ("say", "the answer")
QUESTION = ("tool", "AskUserQuestion", {"questions": [{
    "question": "Which colour?", "header": "Colour", "multiSelect": False,
    "options": [{"label": "Red", "description": "red"}, {"label": "Blue", "description": "blue"}]}]})
CLAUDE = {
    "turns": (c_turns, [SAYS, ("say", "another answer")]),
    "steer": (steering(None), [("run", wait(7)), SAYS]),
    "steer-next": (steering("next"), [("run", wait(7)), SAYS]),
    "steer-now": (steering("now"), [("run", wait(7)), SAYS]),
    "steer-now-human": (steering("now-human"), [("run", wait(7)), SAYS]),
    "steer-later": (steering("later"), [("run", wait(7)), SAYS]),
    "steer-text": (c_steer_text, [("slow", 8, "the slow answer"), SAYS]),
    "ask-allow": (asking(ALLOW), [("run", wait(0)), SAYS]),
    "ask-allow-plain": (asking(PLAIN), [("run", wait(0)), SAYS]),
    "ask-deny": (asking(DENY), [("run", wait(0)), SAYS]),
    "ask-wait": (asking(ALLOW, 150), [("run", wait(0)), SAYS]),
    "ask-long": (asking(ALLOW, 1000), [("run", wait(0)), SAYS]),
    "ask-question": (asking(ALLOW), [QUESTION, SAYS]),
    # As a task that only reads has it: the server's tool is taken away with the
    # others, and it is asked all the same.
    "ask-reading": (asking(DENY, more=("--disallowedTools", "Edit", "Write", "Bash", "mcp__*", "AskUserQuestion")),
                    [("tool", "WebFetch", {"url": "https://example.com/", "prompt": "What is it?"}), SAYS]),
    "ask-edit": (asking(DENY), [("tool", "Write", {"file_path": os.path.abspath(os.sep) + "termos-trial.txt", "content": "x"}), SAYS]),
    "no-asker": (c_no_asker, [("run", wait(0)), SAYS]),
    "interrupt": (interrupting("request"), [("run", wait(12)), SAYS]),
    "interrupt-asked": (interrupting("request", ALLOW), [("run", wait(0)), SAYS]),
    "interrupt-signal": (interrupting("signal"), [("run", wait(12)), SAYS]),
    "resume": (c_resume, [SAYS]),
    "closed": (c_closed, [("run", wait(6)), SAYS]),
    "background": (c_background, [("run", wait(8), {"run_in_background": True}), SAYS]),
    "background-closed": (c_background_closed, [("run", wait(8), {"run_in_background": True}), SAYS]),
    "limit": (c_limit, [("limit",)] * 30),
    "wrong": (c_wrong, []),
}


# --- Codex -------------------------------------------------------------------

class Codex:
    """The client's side of `codex app-server`."""

    def __init__(self, c, program, answer="accept", delay=0, first=True):
        self.c, self.n, self.answer, self.delay, self.asked = c, 0, answer, delay, []
        home = os.path.join(c.home, ".codex")
        self.config = os.path.join(home, "config.toml")
        if first:
            os.makedirs(home, exist_ok=True)
            with open(self.config, "w", encoding="utf-8") as f:
                f.write(f'model = "fixture-model"\nmodel_provider = "fixture"\n[model_providers.fixture]\nname = "fixture"\n'
                        f'base_url = "http://127.0.0.1:{c.model.port}/v1"\nwire_api = "responses"\n'
                        'stream_max_retries = 0\nrequest_max_retries = 0\n')
        self.program, self.env = program, {"CODEX_HOME": home}

    def begin(self):
        self.c.start([self.program, "app-server"], self.env)
        got = self.call("initialize", {"clientInfo": {"name": "termos_trial", "title": "Trial", "version": "1"}})
        self.c.send({"method": "initialized"})
        return got

    def call(self, method, params, limit=SLOW):
        self.n += 1
        n = self.n
        self.c.send({"method": method, "id": n, "params": params})
        return self.c.until(lambda e: e.get("id") == n and "method" not in e, limit, self.other)

    def other(self, e):
        """The server asks something."""
        if "method" in e and "id" in e:
            self.asked.append(e)
            if self.answer is not None:
                time.sleep(self.delay)
                self.c.send({"id": e["id"], "result": {"decision": self.answer}})

    def until(self, method, limit=SLOW):
        def right(e):
            if e.get("method") == method:
                return True
            return False
        return self.c.until(right, limit, self.other)

    def thread(self, policy="never", sandbox="workspace-write", **more):
        # Without `cwd`: with it Codex writes down that the project is trusted.
        r = self.call("thread/start", {"sandbox": sandbox, "approvalPolicy": policy, **more})
        return ((r or {}).get("result") or {}).get("thread", {}).get("id"), r

    def turn(self, thread, text):
        r = self.call("turn/start", {"threadId": thread, "input": [{"type": "text", "text": text}]})
        return ((r or {}).get("result") or {}).get("turn", {}).get("id")


def ended(e):
    if e is None:
        return "nothing"
    turn = (e.get("params") or {}).get("turn") or {}
    return f"{turn.get('status')} {json.dumps(turn.get('error'))[:500]}"


def x_turns(c, program):
    x = Codex(c, program)
    c.result("initialize", json.dumps(x.begin())[:400])
    with open(x.config, encoding="utf-8") as f:
        before = f.read()
    thread, r = x.thread()
    c.result("thread/start", json.dumps(r)[:1200])
    with open(x.config, encoding="utf-8") as f:
        c.result("its settings are as they were", f.read() == before)
    for text in ("the first message", "the second message"):
        x.turn(thread, text)
        c.result(text, ended(x.until("turn/completed")))
    c.result("its end", c.close())


def x_trust(c, program):
    """Whether it takes a yes for the project's own settings that nobody gave."""
    x = Codex(c, program)
    x.begin()

    def settings():
        with open(x.config, encoding="utf-8") as f:
            return f.read()

    before = settings()
    for named in (False, True):
        _, r = x.thread(**({"cwd": c.project} if named else {}))
        c.result(f"cwd named: {named}; it works in", ((r or {}).get("result") or {}).get("cwd"))
        c.result(f"cwd named: {named}; it writes", settings().replace(before, "") or "nothing")
    c.result("its end", c.close())


def x_steer(c, program):
    x = Codex(c, program)
    x.begin()
    thread, _ = x.thread()
    turn = x.turn(thread, "begin")
    c.until(lambda e: e.get("method") == "item/started" and e["params"]["item"]["type"] == "commandExecution", on=x.other)
    time.sleep(1.5)
    wrong = x.call("turn/steer", {"threadId": thread, "input": [{"type": "text", "text": "WRONG turn"}], "expectedTurnId": "none"})
    c.result("another turn's id", json.dumps(wrong)[:300])
    right = x.call("turn/steer", {"threadId": thread, "input": [{"type": "text", "text": "STEER to the left"}], "expectedTurnId": turn,
                                  "clientUserMessageId": "termos-7"})
    c.result("steer", json.dumps(right)[:300])
    c.result("the turn", ended(x.until("turn/completed")))
    c.result("the model sees it in request", c.model.saw("STEER"))
    c.result("it says that it was read", any('"clientId":"termos-7"' in line for line in c.lines))
    c.result("the command went on to its end", c.waited())
    late = x.call("turn/steer", {"threadId": thread, "input": [{"type": "text", "text": "LATE"}], "expectedTurnId": turn})
    c.result("after the turn", json.dumps(late)[:300])
    c.result("its end", c.close())


def x_interrupt(c, program):
    x = Codex(c, program)
    x.begin()
    thread, _ = x.thread()
    turn = x.turn(thread, "begin")
    c.until(lambda e: e.get("method") == "item/started" and e["params"]["item"]["type"] == "commandExecution", on=x.other)
    time.sleep(1.5)
    began = time.monotonic()
    c.result("interrupt", json.dumps(x.call("turn/interrupt", {"threadId": thread, "turnId": turn}))[:200])
    c.result("the turn", ended(x.until("turn/completed", 20)))
    c.result("after", f"{time.monotonic() - began:.1f} s")
    time.sleep(12)
    c.result("the command went on to its end", c.waited())
    x.turn(thread, "something else")
    c.result("the next turn", ended(x.until("turn/completed", 20)))
    c.result("its end", c.close())


def x_asks(answer, delay=0, policy="on-request", interrupt=False):
    def run(c, program):
        x = Codex(c, program, answer, delay)
        x.begin()
        thread, _ = x.thread(policy)
        turn = x.turn(thread, "begin")
        if interrupt:
            c.until(lambda e: "method" in e and "id" in e)
            time.sleep(1)
            x.call("turn/interrupt", {"threadId": thread, "turnId": turn})
        c.result("the turn", ended(x.until("turn/completed", SLOW + delay)))
        c.result("it asks", [json.dumps(e)[:900] for e in x.asked])
        c.result("the command ran", c.waited())
        c.result("its end", c.close())
    return run


def x_resume(c, program):
    x = Codex(c, program)
    x.begin()
    thread, _ = x.thread()
    x.turn(thread, "remember BLUE")
    x.until("turn/completed")
    c.close()
    x = Codex(c, program, first=False)
    x.begin()
    r = x.call("thread/resume", {"threadId": thread, "cwd": c.project, "sandbox": "read-only", "approvalPolicy": "never"})
    c.result("thread/resume", json.dumps(r)[:700])
    x.turn(thread, "which colour")
    c.result("the turn", ended(x.until("turn/completed")))
    c.result("the model still sees the first message", any("BLUE" in t for t in texts(c.model.requests()[-1][2] if c.model.requests() else [])))
    none = x.call("thread/resume", {"threadId": "00000000-0000-7000-8000-000000000000", "cwd": c.project})
    c.result("a thread that is not there", json.dumps(none)[:300])
    c.close()
    c.start([program, "exec", "--json", "--skip-git-repo-check", "--sandbox", "read-only", "resume", thread, "-"], x.env)
    c.child.stdin.write("which colour, once more")
    c.child.stdin.close()
    c.until(lambda e: e.get("type") == "turn.completed")
    c.result("codex exec goes on with it", any("once more" in t for t in texts(c.model.requests()[-1][2]))
             and any("BLUE" in t for t in texts(c.model.requests()[-1][2] if c.model.requests() else [])))


def x_limit(c, program):
    x = Codex(c, program)
    x.begin()
    thread, _ = x.thread()
    x.turn(thread, "begin")
    c.result("the turn", ended(x.until("turn/completed", 90)))
    c.result("its end", c.close())


def x_closed(c, program):
    x = Codex(c, program)
    x.begin()
    thread, _ = x.thread()
    x.turn(thread, "begin")
    c.until(lambda e: e.get("method") == "item/started" and e["params"]["item"]["type"] == "commandExecution")
    c.result("its input ends in the middle of a turn", c.close(30))
    time.sleep(8)
    c.result("the command went on to its end", c.waited())


PATCH = "apply_patch <<'EOF'\n*** Begin Patch\n*** Add File: ../beside.txt\n+one line\n*** End Patch\nEOF"
OUTSIDE = {"sandbox_permissions": "require_escalated", "justification": "It needs the network."}
CODEX = {
    "turns": (x_turns, [SAYS, ("run", wait(0)), SAYS]),
    "trust": (x_trust, []),
    "steer": (x_steer, [("run", wait(7)), SAYS]),
    "interrupt": (x_interrupt, [("run", wait(10)), SAYS]),
    "asks-accept": (x_asks("accept"), [("run", wait(0), OUTSIDE), SAYS]),
    "asks-decline": (x_asks("decline"), [("run", wait(0), OUTSIDE), SAYS]),
    "asks-wait": (x_asks("accept", 150), [("run", wait(0), OUTSIDE), SAYS]),
    "asks-long": (x_asks("accept", 1000), [("run", wait(0), OUTSIDE), SAYS]),
    "asks-interrupt": (x_asks(None, interrupt=True), [("run", wait(0), OUTSIDE), SAYS]),
    "asks-never": (x_asks("accept", policy="never"), [("run", wait(0), OUTSIDE), SAYS]),
    "asks-change": (x_asks("decline"), [("run", PATCH), SAYS]),
    "asks-sandboxed": (x_asks("accept"), [("run", "echo x > ../beside"), ("run", wait(0)), SAYS]),
    "resume": (x_resume, [SAYS]),
    "limit": (x_limit, [("limit",)] * 20),
    "closed": (x_closed, [("run", wait(6)), SAYS]),
}


def main():
    program, which, work, *names = sys.argv[1:]
    cases = {"claude": CLAUDE, "codex": CODEX}[which]
    if os.name == "nt":
        cases.pop("interrupt-signal", None)
    broken = []

    def one(name):
        c = Case(name, os.path.abspath(work), cases[name][1])
        try:
            cases[name][0](c, program)
        except Exception as e:  # noqa: BLE001
            broken.append(name)
            c.results.append(f"== BROKEN {name}: {type(e).__name__}: {e}")
        finally:
            c.end()
        return c.report()

    # The long waits (17 minutes) only by name.
    names = names or [n for n in cases if not n.endswith("-long")]
    with concurrent.futures.ThreadPoolExecutor(4) as pool:
        for text in pool.map(one, names):
            print(text, flush=True)
    sys.exit(1 if broken else 0)


main()
