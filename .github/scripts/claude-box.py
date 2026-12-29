# SPDX-License-Identifier: GPL-3.0-or-later
"""Reads what claude-box.sh made and says everything that is not as it should
be: what the plan's log says, what the command and the hook could do, and
whether the conversation went on.

Usage: claude-box.py RUN LOG REQUESTS.jsonl HOOK.txt
"""

import json
import sys

run, log, requests, hook = sys.argv[1:]
wrong = []


def read(path):
    try:
        with open(path, encoding="utf-8", errors="replace") as f:
            return f.read()
    except OSError as e:
        wrong.append(f"{path} is not there ({e.strerror})")
        return ""


def compare(who, text, want):
    got = dict(l.split()[1:3] for l in text.splitlines() if l.startswith("box ") and len(l.split()) == 3)
    if not got:
        wrong.append(f"{who} did not run box.sh; it said: {text[:2000]!r}")
        return
    for name, answer in want.items():
        if got.get(name) != answer:
            wrong.append(f"{who}: {name} is {got.get(name)}, not {answer}")


said = read(log)
for words in ("Claude Code runs in TermOS's sandbox", "Claude Code runs its commands in its own sandbox"):
    if words not in said:
        wrong.append(f"the plan's log does not say: {words}")
record = run.endswith("-record")
words = "reached besides what was allowed: " if record else "refused: "
if not any(words in l and "example.com" in l for l in said.splitlines()):
    wrong.append(f"the plan's log does not name example.com after {words!r}")
if not record and "Claude Code reaches only what it needs" not in said:
    wrong.append("the plan's log does not say that the network is limited")
for line in said.splitlines():
    if "refused" in line or "reached besides" in line:
        print(line.strip())
for words in (
    "and it cannot be used",
    "runs without TermOS's sandbox",
    "cannot be continued",
    "were not run",
    "was not run",
    "something replaced",
    "changed while it ran",
):
    if words in said:
        line = next(l for l in said.splitlines() if words in l)
        wrong.append(f"the plan's log says: {line.strip()}")

results = []
rounds = 0
for line in read(requests).splitlines():
    body = json.loads(json.loads(line)["body"] or "{}")
    messages = body.get("messages") or []
    blocks = [b for m in messages if isinstance(m.get("content"), list) for b in m["content"]]
    blocks = [b for b in blocks if isinstance(b, dict)]
    mine = [b for b in blocks if b.get("type") == "tool_result"]
    results += [json.dumps(b) for b in mine if json.dumps(b) not in results]
    # The second round has the first one before it.
    if mine and "the fixture fails" in json.dumps(messages):
        rounds += 1
if not results:
    wrong.append("Claude Code sent no result of the command: it did not come to it")


def text_of(result):
    content = json.loads(result).get("content")
    if isinstance(content, list):
        return "\n".join(b.get("text", "") for b in content if isinstance(b, dict))
    return content or ""


held = dict.fromkeys(("home", "git", "git-file", "settings", "ssh", "others", "token"), "no")
for r in results[:1]:
    print("--- the command:")
    print(text_of(r))
    own = {"profile": "no", "state": "no"}
    if run.endswith("-busy"):
        # Whoever saves the file as a new one takes away what hides it, in each
        # sandbox: a limit that docs/harness.md names. Else it is chance.
        del own["state"]
    compare("the command", text_of(r), {"worktree": "yes", "network": "no", "elsewhere": "no", "filtered": "yes", **own, **held})
own = {"profile": "yes", "state": "yes"}
compare("the hook", read(hook), {"worktree": "yes", "network": "yes", "elsewhere": "yes" if record else "no", "filtered": "yes", **own, **held})
if results and not rounds:
    wrong.append("what the check said was not sent into the same conversation (--resume)")

for w in wrong:
    print(f"::error::Claude Code in the sandbox, {run}: {w}")
sys.exit(1 if wrong else 0)
