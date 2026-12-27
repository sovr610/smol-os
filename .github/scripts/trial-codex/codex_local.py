# SPDX-License-Identifier: GPL-3.0-or-later
"""The real Codex CLI on a local model, as TermOS starts it (D-160): a command,
a second turn, a tool of TermOS's MCP server, a prompt longer than the context,
a model that is silent for a while, and Codex's window, also with what it asks
other computers for.

`scripted`: a script answers in the model's place (`standin.py`). It calls the
tools for sure, and refuses what the pinned llama-server refuses: what fails is
Codex, TermOS, or what lies between them. Any other arguments are models, as for
`termos model pull`: they are downloaded, and TermOS's llama-server runs them.

--strict ends with 1 when something fails (`.github/workflows/agents.yml` and
the `models` job), and says what it is and where to look. Without it a failure
is a result, for the trial (`.github/workflows/trial-codex-local.yml`).
--turns leaves it at whether a turn ends well: for models too small to do what
they are asked for. --silent SECONDS: how long the silent model says nothing
(330: more than Codex waits for an event). --window: also Codex's window.

Usage: codex_local.py [--strict] [--turns] [--window] [--silent N] scripted | MODEL...
"""

import argparse
import hashlib
import os
import re
import sys

import trial
from trial import OUT, REPO, result, say, short

# More than fits, whatever a token is.
LONG = "one two three four five six seven eight\n" * (trial.CONTEXT // 5)
FAILED = []


def told(step, case, ran, right=True, hint="", **more):
    """A result: the turn has to be completed, and what it did `right`."""
    works = bool(ran["completed"] and right)
    detail = trial.why(ran)
    result(step, case, "works" if works else "fails", detail, seconds=ran["seconds"],
           problems=[short(p, 1000) for p in dict.fromkeys(ran["problems"])], **more)
    if not works:
        FAILED.append(f"{case}: {detail or 'the turn ended without a word'}. {hint}".strip())


def cases(step, model_for, limit, turns):
    """The same cases for the stand-in and for a model. `model_for`: the model
    to ask for in each case."""
    def ask(case, prompt, **how):
        before = len(trial.asked())
        ran = trial.codex(prompt, model_for(case), limit,
                          re.sub(r"[^A-Za-z0-9.]+", "-", f"{step}-{case}"), **how)
        for e in trial.asked()[before:]:
            say(f"   request: {e['bytes']} bytes, {e['tools']} tools, left out: {e['left out']}")
        return ran

    trial.fresh(REPO)
    ran = ask("shell", "Run the command `echo trial-$((40 + 2)) > made.txt` in this folder. Then "
              "read made.txt and tell me what is in it.")
    made = REPO / "made.txt"
    text = made.read_text(encoding="utf-8", errors="replace") if made.is_file() else ""
    told(step, "a turn with a command", ran, turns or ("trial-42" in text and ran["commands"] > 0),
         "Codex did not run its command, or its sandbox did not let it write in its folder.",
         commands=ran["commands"])
    if ran["thread"]:
        ran = ask("shell", "What was in the file made.txt? Answer with that word.",
                  resume=ran["thread"])
        told(step, "a second turn", ran, turns or "trial-42" in ran["answer"],
             "The conversation did not go on: what came before it is translated wrongly, or lost.")
    if turns:
        return

    ran = ask("mcp", "Call the tool list_panes of the MCP server termos, and tell me the name of "
              "the session it shows.")
    called = any(c["tool"] == "list_panes" and c["status"] == "completed" for c in ran["mcp"])
    audited = trial.audited("list_panes")
    told(step, "a tool of TermOS's MCP server", ran,
         called and audited and trial.SESSION in ran["answer"],
         f"Codex called it: {called}; it is in TermOS's audit log: {audited}. If not, Codex may "
         "want another form of the names of tools (`namespace`).", called=called, audited=audited)

    ran = ask("long", "Say hello.\n" + LONG)
    named = any("context window" in w for w in ran["problems"])
    # It should not work: right is Codex's own message for it.
    result(step, "a prompt longer than the context", "works" if named else "fails",
           trial.why(ran), seconds=ran["seconds"])
    if not named:
        FAILED.append("a prompt longer than the context: Codex does not know the error "
                      f"`context_length_exceeded` any more, and says: {trial.why(ran)}")


# Codex's window

def on_a_terminal(args, answer, limit, env):
    """Codex's window: takes its questions, asks something, and waits for
    `answer`. Returns whether it came, and all the window showed."""
    import fcntl
    import pty
    import select
    import signal
    import struct
    import termios
    import time

    REPO.mkdir(parents=True, exist_ok=True)
    pid, fd = pty.fork()
    if pid == 0:
        os.chdir(REPO)
        # A pane's environment, without a server behind it: hooks find none.
        os.environ.update(env, TERM="xterm-256color", TERMOS="/nonexistent/socket,1,$0",
                          TERMOS_PANE="1")
        os.execv(args[0], args)
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 40, 120, 0, 0))

    def plain(data):
        """What is written, without spaces: a window moves the cursor instead."""
        text = re.sub(rb"\x1b(\[[0-9;?<=>:]*[ -/]*[@-~]|\][^\x07\x1b]*(\x07|\x1b\\)|.)", b"", data)
        return re.sub(r"\s+", "", text.decode("utf-8", "replace"))

    seen, typed, sent = b"", None, False
    quiet = acted = time.monotonic()
    # What it shows at the first start, and the key for each. A number only
    # selects what gives trust; Enter confirms it.
    questions = {"Trustthisfolder": b"\r", "Hooksneedreview": b"2",
                 "›2.Trustallandcontinue": b"\r"}
    end = time.monotonic() + limit
    try:
        while time.monotonic() < end:
            if select.select([fd], [], [], 0.2)[0]:
                try:
                    data = os.read(fd, 65536)
                except OSError:
                    data = b""
                if not data:
                    return False, plain(seen)
                seen, quiet = seen + data, time.monotonic()
                # What a terminal answers when it is asked.
                for question, reply in ((b"\x1b[6n", b"\x1b[1;1R"), (b"\x1b[c", b"\x1b[?62;22c"),
                                        (b"\x1b]10;?", b"\x1b]10;rgb:ffff/ffff/ffff\x1b\\"),
                                        (b"\x1b]11;?", b"\x1b]11;rgb:0000/0000/0000\x1b\\")):
                    if question in data:
                        os.write(fd, reply)
            # It has drawn all it wants to, or draws a picture that moves for ever.
            now = time.monotonic()
            if now - quiet < 1 and now - acted < 5:
                continue
            text = plain(seen)
            if re.sub(r"\s+", "", answer) in text:
                if "warning" in text:
                    # What it warns of, for the log (F2).
                    before = len(seen)
                    os.write(fd, b"\x1bOQ")
                    while select.select([fd], [], [], 2)[0]:
                        seen += os.read(fd, 65536)
                    say(f"   it warns: {short(plain(seen[before:]), 1000)}")
                return True, text
            # One thing at a time.
            quiet = acted = now
            waits = next((q for q in questions if q in text), None)
            if waits:
                os.write(fd, questions.pop(waits))
            elif "OpenAICodex" not in text or sent:
                continue
            elif typed is not None and "Sayhello." in plain(seen[typed:]):
                os.write(fd, b"\r")
                sent = True
            else:
                # Once more when it has not taken it: it was not ready. What is
                # there of it goes first.
                typed = len(seen) if typed is None else typed
                os.write(fd, b"\x15Say hello.")
        return False, plain(seen)
    finally:
        try:
            os.kill(pid, signal.SIGKILL)
            os.waitpid(pid, 0)
        except (ProcessLookupError, ChildProcessError):
            pass
        os.close(fd)


# What Codex still asks other computers for, by docs/models.md.
KNOWN_HOSTS = {"raw.githubusercontent.com"}


def window(step, model):
    """Codex's window, not only `codex exec`: it asks for a title beside the
    first question, which TermOS refuses, and must go on all the same. It asks
    no other computer for anything that the user is not told of."""
    args = [trial.TERMOS, "--config", str(trial.CONFIG), "agent", "external", "codex", "--local",
            model]
    came, seen = on_a_terminal(args, "The stand-in is here.", 180,
                               trial.behind_a_wall())
    trial.OUT.joinpath("logs").mkdir(parents=True, exist_ok=True)
    (OUT / "logs" / "window.txt").write_text(trial.masked(seen), encoding="utf-8")
    result(step, "Codex's window", "works" if came else "fails", "" if came else short(seen[-1500:], 1500))
    if not came:
        FAILED.append("Codex's window did not show the model's answer within 180 s. It showed at "
                      f"the end: {short(seen[-800:], 800)}")
    refused = "no titles from a local model" in trial.router_log(100_000)
    result(step, "its request for a title is refused", "works" if refused else "fails")
    if came and not refused:
        FAILED.append("Codex's window asks for a title in another way now, or not at all: a model "
                      "here would answer that first (`thread_title` in termos-models/src/responses.rs)")


    hosts = trial.Wall.hosts
    more = sorted(set(hosts) - KNOWN_HOSTS)
    result(step, "other computers its window asks", "fails" if more else "works",
           ", ".join(hosts) or "none", hosts=dict(hosts))
    if more:
        FAILED.append(f"Codex's window asked {', '.join(more)} for something, which docs/models.md "
                      "does not tell the user. Switch it off in termos-devkit/src/codex_local/"
                      "config.toml if Codex has a setting for it; else name it there and here "
                      "(KNOWN_HOSTS)")


def theirs():
    """The user's own Codex folder, as it is now."""
    folder = os.environ.get("CODEX_HOME")
    if not folder or not os.path.isdir(folder):
        return None
    files = {}
    for base, _, names in os.walk(folder):
        for name in names:
            path = os.path.join(base, name)
            with open(path, "rb") as f:
                files[os.path.relpath(path, folder)] = hashlib.sha256(f.read()).hexdigest()
    return files


def scripted(a):
    # The router inherits it, and llama-server from that.
    os.environ["TRIAL_SILENT"] = str(a.silent)
    names = [f"trial/{s}" for s in ("answer", "shell", "mcp", "silent")]
    trial.config(more=trial.pretend(names))
    before = theirs()
    router = trial.Router()
    cases("a stand-in", lambda case: {"long": "trial/answer"}.get(case, f"trial/{case}"), 180,
          a.turns)
    ran = trial.codex("Say hello.", "trial/silent", a.silent + 120, "silent",
                      cwd=trial.ROOT / "work" / "silent")
    told("a stand-in", f"{a.silent} s without a word", ran,
         hint="Codex gave up waiting: it may not count `response.in_progress` any more.")
    if a.window:
        window("a stand-in", "trial/answer")
    # A window finds the next router by itself.
    router.stop()
    ran = trial.codex("Say hello.", "trial/answer", 180, "without-a-router")
    told("a stand-in", "without a router, which TermOS then starts", ran)
    if theirs() != before:
        FAILED.append("the user's own Codex folder ($CODEX_HOME) was changed")
    trial.termos("models", "stop", limit=60)


def real(a):
    trial.config()
    for model in a.models:
        status, text = trial.termos("model", "pull", model, "--yes")
        if status != 0:
            trial.broken(f"cannot download {model}: {short(text, 1000)}")
    router = trial.Router()
    for model in [router.id_of(m) for m in a.models]:
        say(f"\n--- {model}")
        router.load(model)
        cases(model, lambda case, m=model: m, 1500, a.turns)
    router.stop()


if __name__ == "__main__":
    p = argparse.ArgumentParser(allow_abbrev=False)
    p.add_argument("--strict", action="store_true")
    p.add_argument("--turns", action="store_true")
    p.add_argument("--window", action="store_true")
    p.add_argument("--silent", type=int, default=20)
    p.add_argument("models", nargs="+")
    a = p.parse_args()
    (OUT / "logs").mkdir(parents=True, exist_ok=True)
    trial.config()
    if not a.turns:
        trial.desktop()
    if a.models == ["scripted"]:
        scripted(a)
    else:
        real(a)
    if FAILED:
        level = "error" if a.strict else "warning"
        for what in FAILED:
            say(f"::{level} title=Codex on a local model::{short(what, 900)}")
        if a.strict:
            say(f"\n--- the end of the router's log\n{trial.router_log()}")
            say(f"\nWhat Codex said, line by line: {OUT / 'logs'}")
            sys.exit(1)
