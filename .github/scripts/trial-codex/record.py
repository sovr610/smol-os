# SPDX-License-Identifier: GPL-3.0-or-later
"""Step 1 of the trial (`.github/workflows/trial-codex-local.yml`): what the
real Codex sends to a model it does not know. A stand-in takes every request,
writes it down and gives a short answer.

Shows the tools by type and name, the items of the input in their order, the
size of it all, and which hosts Codex tries to reach besides the model: with
TermOS's MCP server and without, on a second request and in a second turn.

Usage: record.py
"""

import json
import os
import re
import shutil
import socketserver
import threading
from collections import Counter

import standin
import trial
from trial import OUT, ROOT, result, say, short

HOSTS = Counter()


class Wall(socketserver.StreamRequestHandler):
    """A proxy for Codex's other requests that lets none through, and remembers
    where they were to go."""

    def handle(self):
        first = self.rfile.readline(4096).decode("latin-1").split()
        if len(first) > 1:
            HOSTS[re.sub(r"^https?://([^/]+).*", r"\1", first[1])] += 1
        while self.rfile.readline(65536).strip():
            pass
        self.wfile.write(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")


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

    base = trial.base_prompt()
    result("record", "base prompt", "info", f"{len(base.encode())} bytes", bytes=len(base.encode()))
    trial.catalog(["trial/answer", "trial/shell"], base)
    first = trial.recorded(ROOT / "first.jsonl")[0]

    def ask(name, model="trial/answer", resume=None, env=None, before=(), **how):
        record = ROOT / f"{name.replace(' ', '-')}.jsonl"
        record.unlink(missing_ok=True)
        backend = standin.serve(record=record, lenient=True)
        threading.Thread(target=backend.serve_forever, daemon=True).start()
        ran = trial.codex("Say hello.", f"http://127.0.0.1:{backend.server_address[1]}", model, 180,
                          f"record-{name.replace(' ', '-')}", resume=resume, env=env, before=before,
                          **how)
        backend.shutdown()
        return ran, trial.recorded(record)

    seen = {"without a catalog": first}
    for name, how in (("as in the plan", {}), ("without MCP", {"mcp": False}),
                      ("fewer tools", {"options": trial.LEAN}),
                      ("fewer tools and no MCP", {"options": trial.LEAN, "mcp": False})):
        ran, bodies = ask(name, **how)
        if not bodies:
            trial.broken(f"no request in the run {name!r}: {trial.why(ran)}")
        seen[name] = bodies[0]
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
    wall = socketserver.ThreadingTCPServer(("127.0.0.1", 0), Wall)
    wall.daemon_threads = True
    threading.Thread(target=wall.serve_forever, daemon=True).start()
    at = f"http://127.0.0.1:{wall.server_address[1]}"
    env = {k: at for k in ("HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy", "ALL_PROXY")}
    env["NO_PROXY"] = env["no_proxy"] = "127.0.0.1,localhost"
    calls = ROOT / "connections.txt"
    before = (["strace", "-f", "-qq", "-e", "trace=connect", "-o", str(calls)]
              if shutil.which("strace") else [])
    ran, _ = ask("other hosts", env=env, before=before)
    names = ", ".join(f"{h} ({n} times)" for h, n in HOSTS.most_common()) or "none"
    result("record", "other hosts, by proxy", "info", names, hosts=dict(HOSTS))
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
