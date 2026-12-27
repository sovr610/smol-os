# SPDX-License-Identifier: GPL-3.0-or-later
"""Step 1 of the trial (`.github/workflows/trial-codex-local.yml`): what the
real Codex sends when TermOS starts it on a local model. A stand-in takes every
request, writes it down and gives a short answer.

Shows the tools by type and name, the items of the input in their order, the
size of it all, and which hosts Codex tries to reach besides the model: with
TermOS's MCP server and without, on a second request and in a second turn, and
what reaches the model once TermOS's router has translated it.

Usage: record.py
"""

import json
import os
import re
import shutil
import threading
from collections import Counter

import standin
import trial
from trial import OUT, ROOT, result, say, short

def size(value):
    return len(json.dumps(value, ensure_ascii=False).encode())


def describe(name, body):
    """Prints one request, and returns what the report needs of it."""
    tools, items = body.get("tools") or [], body.get("input") or []
    say(f"\n-- {name}: {size(body)} bytes, about {size(body) // 4} tokens "
        f"(tools {size(tools)} bytes, input {size(items)} bytes)")
    kinds = {}
    for t in tools:
        names = kinds.setdefault(t.get("type"), [])
        if t.get("type") == "namespace":
            names.append(f"{t.get('name')} ({', '.join(m.get('name') for m in t.get('tools') or [])})")
        else:
            names.append(t.get("name") or t.get("type"))
        say(f"   tool  {t.get('type'):<10} {names[-1]}  {size(t)} bytes")
    order = []
    for i in items:
        texts = [c.get("text") or f"[{c.get('type')}]" for c in i.get("content") or []
                 if isinstance(c, dict)]
        what = i.get("role") or i.get("type")
        order.append(what)
        say(f"   input {what:<21} {size(i):>6} bytes  {short(' | '.join(texts) or i.get('name') or '', 90)}")
    others = {k: v for k, v in body.items() if k not in ("tools", "input", "client_metadata")}
    say(f"   other fields: {json.dumps(others)}")
    (OUT / "record").mkdir(parents=True, exist_ok=True)
    (OUT / "record" / f"{name.replace(' ', '-')}.json").write_text(json.dumps(body, indent=1),
                                                                 encoding="utf-8")
    return {"bytes": size(body), "tool_bytes": size(tools), "tools": kinds, "order": order}


def main():
    ran = trial.run([trial.CODEX, "--version"], 60)
    if ran["exit"] != 0:
        trial.broken("Codex does not run")
    result("record", "version", "info", " ".join(line for _, line in ran["lines"]))

    # What the router sends on; Codex is told to ask another one below.
    after = ROOT / "after.jsonl"
    after.unlink(missing_ok=True)
    trial.config(more=trial.pretend(["trial/answer", "trial/shell"], after))

    def ask(name, model="trial/answer", options=(), **how):
        record = ROOT / f"{name.replace(' ', '-')}.jsonl"
        record.unlink(missing_ok=True)
        backend = standin.serve(record=record, lenient=True)
        threading.Thread(target=backend.serve_forever, daemon=True).start()
        url = f"http://127.0.0.1:{backend.server_address[1]}/v1"
        ran = trial.codex("Say hello.", model, 180, f"record-{name.replace(' ', '-')}",
                          options=[f'model_providers.termos-local.base_url="{url}"', *options], **how)
        backend.shutdown()
        return ran, trial.recorded(record)

    seen = {}
    for name, how in (("the first question", {}), ("without MCP", {"mcp": False})):
        ran, bodies = ask(name, **how)
        if not bodies:
            trial.broken(f"no request in the run {name!r}: {trial.why(ran)}")
        seen[name] = bodies[0]
    ran = trial.codex("Say hello.", "trial/answer", 180, "record-through-termos")
    bodies = trial.recorded(after)
    if not bodies:
        trial.broken(f"nothing came through TermOS's router: {trial.why(ran)}\n{trial.router_log()}")
    seen["the same, from the router to the model"] = bodies[-1]
    for name, body in seen.items():
        about = describe(name, body)
        tools = "; ".join(f"{k}: {', '.join(v)}" for k, v in about["tools"].items())
        result("record", name, "info", f"{about['bytes']} bytes, tools {about['tool_bytes']} bytes; "
               f"{tools}; input: {', '.join(about['order'])}", **about)

    # After a call, and in the next turn: which items come back, and in what form.
    ran, bodies = ask("after a call", model="trial/shell")
    if len(bodies) > 1:
        about = describe("after a call", bodies[1])
        result("record", "after a call", "info", ", ".join(about["order"]), **about)
    if ran["thread"]:
        _, bodies = ask("second turn", model="trial/shell", resume=ran["thread"])
        if bodies:
            about = describe("second turn", bodies[0])
            result("record", "second turn", "info", ", ".join(about["order"]), **about)

    # Other hosts. What goes through a proxy as the environment asks is turned
    # away and counted; what does not is in the list of connections.
    calls = ROOT / "connections.txt"
    before = (["strace", "-f", "-qq", "-e", "trace=connect", "-o", str(calls)]
              if shutil.which("strace") else [])
    ran, _ = ask("other hosts", env=trial.behind_a_wall(), before=before)
    names = ", ".join(f"{h} ({n} times)" for h, n in trial.Wall.hosts.most_common()) or "none"
    trial.termos("models", "stop", limit=60)
    result("record", "other hosts, by proxy", "info", names, hosts=dict(trial.Wall.hosts))
    if calls.is_file():
        text = calls.read_text(encoding="utf-8", errors="replace")
        found = Counter(f"{ip}:{port}" for port, ip in
                        re.findall(r'sin_port=htons\((\d+)\), sin_addr=inet_addr\("([^"]+)"', text)
                        if not ip.startswith("127.") and port not in ("0", "53"))
        result("record", "other hosts, directly", "info",
               ", ".join(f"{h} ({n} times)" for h, n in found.most_common()) or "none")
    else:
        result("record", "other hosts, directly", "info", "not looked at: no strace here")


if __name__ == "__main__":
    os.makedirs(OUT / "logs", exist_ok=True)
    main()
