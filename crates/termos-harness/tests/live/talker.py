# SPDX-License-Identifier: GPL-3.0-or-later
"""Claude Code or Codex (by its name) for `live.rs`: holds up its end of the talk
and does what `script` beside it says, a word in each line:

  say TEXT       its answer; the turn ends
  work SECONDS   a tool that runs so long
  ask COMMAND    asks for a command; "yes" or "no" goes into the answer
  limit SECONDS  its plan's limit is reached, which resets so late; it ends
  no-asker       has nobody to ask, and ends (Claude Code)
  die SECONDS    ends after so long, without a word
  hang           reads no more, and does not end
Messages that come meanwhile are read after the tool, as the real ones do. All that
it gets is in `NAME-got`, and what it was started with in `NAME-args`."""

import json
import os
import queue
import subprocess
import sys
import threading
import time

HERE = os.path.dirname(os.path.abspath(sys.argv[0]))
CLAUDE = os.path.basename(sys.argv[0]) == "claude"
NAME = "claude" if CLAUDE else "codex"
ARGS = sys.argv[1:]


def keep(what, text):
    with open(os.path.join(HERE, f"{NAME}-{what}"), "a", encoding="utf-8") as f:
        f.write(text.rstrip("\n") + "\n")


keep("args", json.dumps(ARGS))
with open(os.path.join(HERE, "script"), encoding="utf-8") as f:
    SCRIPT = [line.rstrip("\n") for line in f if line.strip()]
got, answers = queue.Queue(), queue.Queue()
stop = threading.Event()


def out(v):
    sys.stdout.write(json.dumps(v, separators=(",", ":")) + "\n")
    sys.stdout.flush()


def reads():
    for line in sys.stdin:
        keep("got", line)
        v = json.loads(line)
        if v.get("type") == "control_request":
            out({"type": "control_response", "response": {"subtype": "success", "request_id": v["request_id"]}})
            stop.set()
        elif v.get("method") == "turn/interrupt":
            out({"id": v["id"], "result": {}})
            stop.set()
        elif "result" in v and "method" not in v:
            answers.put(v["result"]["decision"] == "accept")
        else:
            got.put(v)
    got.put(None)


threading.Thread(target=reads, daemon=True).start()


class Claude:
    def begin(self):
        v = got.get()
        out({"type": "system", "subtype": "init", "session_id": "s-1", "model": "fixture"})
        return self.read(v)

    def read(self, v):
        out({**v, "isReplay": True})
        return v["message"]["content"]

    def tool(self, command):
        out({"type": "assistant", "session_id": "s-1", "message": {"content": [
            {"type": "tool_use", "id": "x", "name": "Bash", "input": {"command": command}}]}})

    def ask(self, command):
        config = json.loads(ARGS[ARGS.index("--mcp-config") + 1])["mcpServers"]
        (server, how), = config.items()
        assert ARGS[ARGS.index("--permission-prompt-tool") + 1] == f"mcp__{server}__ask"
        p = subprocess.Popen([how["command"], *how["args"]], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)

        def call(n, method, params):
            p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": n, "method": method, "params": params}) + "\n")
            p.stdin.flush()
            return json.loads(p.stdout.readline())["result"]

        call(1, "initialize", {"protocolVersion": "2025-06-18"})
        assert [t["name"] for t in call(2, "tools/list", {})["tools"]] == ["ask"]
        said = call(3, "tools/call", {"name": "ask", "arguments": {
            "tool_name": "Bash", "input": {"command": command}, "tool_use_id": "x"}})
        p.stdin.close()
        p.wait()
        return json.loads(said["content"][0]["text"])["behavior"] == "allow"

    def limit(self, at):
        out({"type": "rate_limit_event", "rate_limit_info": {"status": "rejected", "resetsAt": at}})
        self.result("You've hit your session limit", error=True)

    def result(self, text, error=False):
        out({"type": "result", "subtype": "error_during_execution" if error else "success", "is_error": error,
             "result": text, "session_id": "s-1", "usage": {"input_tokens": 10, "output_tokens": 5}})


class Codex:
    used = 0

    def begin(self):
        v = got.get()
        assert v["method"] == "initialize", v
        out({"id": v["id"], "result": {"userAgent": "x"}})
        assert got.get()["method"] == "initialized"
        v = got.get()
        if v["method"] == "thread/resume":
            out({"id": v["id"], "error": {"code": -32600, "message": "no rollout found for thread id gone"}})
            got.get()
            sys.exit()
        out({"id": v["id"], "result": {"thread": {"id": "t-1"}, "model": "fixture", "approvalsReviewer": "user"}})
        return self.read(got.get())

    def read(self, v):
        p = v["params"]
        out({"id": v["id"], "result": {"turn": {"id": "turn-1"}, "turnId": "turn-1"}})
        if v["method"] == "turn/start":
            out({"method": "turn/started", "params": {"threadId": "t-1", "turn": {"id": "turn-1"}}})
        out({"method": "item/completed", "params": {"threadId": "t-1", "item": {
            "type": "userMessage", "id": "u", "clientId": p.get("clientUserMessageId"), "content": p["input"]}}})
        return p["input"][0]["text"]

    def tool(self, command):
        out({"method": "item/started", "params": {"threadId": "t-1", "item": {
            "type": "commandExecution", "id": "c", "command": command}}})

    def ask(self, command):
        out({"method": "item/commandExecution/requestApproval", "id": 0, "params": {
            "kind": "command", "threadId": "t-1", "itemId": "c", "command": command, "cwd": os.getcwd()}})
        return answers.get()

    def limit(self, at):
        full = {"usedPercent": 100, "windowDurationMins": 300, "resetsAt": at}
        out({"method": "account/rateLimits/updated", "params": {"rateLimits": {
            "primary": full, "secondary": {**full, "usedPercent": 40, "resetsAt": at + 99999}}}})
        out({"method": "turn/completed", "params": {"threadId": "t-1", "turn": {"id": "turn-1", "status": "failed",
            "error": {"message": "You've hit your usage limit.", "codexErrorInfo": "usageLimitExceeded"}}}})

    def result(self, text, error=False):
        self.used += 1
        out({"method": "item/completed", "params": {"threadId": "t-1", "item": {"type": "agentMessage", "id": "a", "text": text}}})
        out({"method": "thread/tokenUsage/updated", "params": {"threadId": "t-1", "tokenUsage": {"total": {
            "inputTokens": 10 * self.used, "outputTokens": 5 * self.used}}}})
        out({"method": "turn/completed", "params": {"threadId": "t-1", "turn": {
            "id": "turn-1", "status": "interrupted" if error else "completed", "error": None}}})


if ARGS[:1] == ["exec"]:
    # As before: its task to the end of its input, and that is all.
    out({"type": "thread.started", "thread_id": "t-1"})
    out({"type": "item.completed", "item": {"type": "agent_message", "text": "done alone"}})
    out({"type": "turn.completed", "usage": {"input_tokens": 10, "output_tokens": 5}})
    sys.exit()
cli = Claude() if CLAUDE else Codex()
prompt = cli.begin()
heard, asked = [], []
while True:
    word, _, rest = (SCRIPT.pop(0) if SCRIPT else "say done").partition(" ")
    if word == "work":
        cli.tool(f"sleep {rest}")
        stop.wait(float(rest))
        while not got.empty() and (m := got.get()) is not None:
            heard.append(cli.read(m))
    elif word == "ask":
        asked.append("yes" if cli.ask(rest) else "no")
    elif word == "limit":
        cli.limit(int(time.time()) + int(rest))
        got.get()
        os._exit(1)
    elif word == "no-asker":
        cli.result("MCP tool (passed via --permission-prompt-tool) not found.", error=True)
        got.get()
        os._exit(1)
    elif word == "die":
        time.sleep(float(rest))
        sys.stdout.flush()
        os._exit(3)
    elif word == "hang":
        cli.tool("something")
        while True:
            time.sleep(60)
    if stop.is_set():
        cli.result("interrupted", error=True)
        got.get()
        break
    if word == "say":
        cli.result(" / ".join([rest, *asked, *(f"heard {h}" for h in heard)]))
        heard, asked = [], []
        m = got.get()
        if m is None:
            break
        heard.append(cli.read(m))
