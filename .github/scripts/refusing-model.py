# SPDX-License-Identifier: GPL-3.0-or-later
"""A stand-in model server for CI, so the agent CLIs run without an
account or a key.

It refuses every request with an error, so a CLI stops at once (after
starting its MCP servers, which is one thing CI looks at), except
Anthropic's Messages API, which gets a short answer, so Claude Code
finishes its turn cleanly; asked for a plan by TermOS's harness, it
answers with a small plan (D-100). With a second argument, every request
is appended to that file as a JSON line (method, path, body), so CI can
check what a CLI sent: the skills it lists, for one (D-098).

With a third argument, the answer to a task of the harness ("This is task
t1") is a call of Claude Code's Bash tool with that command, until its
result has come: so CI sees what a command can do there (D-159).

Usage: refusing-model.py PORT [REQUESTS.jsonl [COMMAND]]
"""

import http.server
import json
import sys

LOG = sys.argv[2] if len(sys.argv) > 2 else None
COMMAND = sys.argv[3] if len(sys.argv) > 3 else None

ANSWER = "Hello from the stand-in."

# What the harness's planner gets (its prompt asks for JSON only).
PLAN = json.dumps({"summary": "Write a note", "tasks": [
    {"id": "t1", "kind": "coding", "title": "Write the note",
     "prompt": "Create NOTE.md saying hello."},
    {"id": "t2", "kind": "review", "title": "Check the note",
     "prompt": "Check NOTE.md.", "depends_on": ["t1"]},
]})


def sse(text):
    return [
        ("message_start", {"type": "message_start", "message": {
            "id": "msg_fixture", "type": "message", "role": "assistant", "model": "fixture-model",
            "content": [], "stop_reason": None, "stop_sequence": None,
            "usage": {"input_tokens": 1, "output_tokens": 1}}}),
        ("content_block_start", {"type": "content_block_start", "index": 0,
                                 "content_block": {"type": "text", "text": ""}}),
        ("content_block_delta", {"type": "content_block_delta", "index": 0,
                                 "delta": {"type": "text_delta", "text": text}}),
        ("content_block_stop", {"type": "content_block_stop", "index": 0}),
        ("message_delta", {"type": "message_delta",
                           "delta": {"stop_reason": "end_turn", "stop_sequence": None},
                           "usage": {"output_tokens": 5}}),
        ("message_stop", {"type": "message_stop"}),
    ]


def call(command):
    """The events of an answer that is one call of Bash."""
    events = sse("")
    events[1] = ("content_block_start", {
        "type": "content_block_start", "index": 0,
        "content_block": {"type": "tool_use", "id": "toolu_fixture", "name": "Bash", "input": {}}})
    events[2] = ("content_block_delta", {
        "type": "content_block_delta", "index": 0,
        "delta": {"type": "input_json_delta",
                  "partial_json": json.dumps({"command": command, "description": "Look around"})}})
    events[4][1]["delta"]["stop_reason"] = "tool_use"
    return events


def wants_a_call(req):
    """A task that has not seen what the command printed. Claude Code also
    asks small things beside it, without its tools."""
    messages = req.get("messages") or []
    if not COMMAND or "This is task t1" not in json.dumps(messages):
        return False
    blocks = [b for m in messages if isinstance(m.get("content"), list) for b in m["content"]]
    if any(isinstance(b, dict) and b.get("type") == "tool_result" for b in blocks):
        return False
    return any(t.get("name") == "Bash" for t in req.get("tools") or [])


class Handler(http.server.BaseHTTPRequestHandler):
    def _body(self):
        n = int(self.headers.get("Content-Length") or 0)
        raw = self.rfile.read(n) if n else b""
        self.raw = raw.decode("utf-8", "replace")
        if LOG:
            with open(LOG, "a", encoding="utf-8") as f:
                f.write(json.dumps({
                    "method": self.command,
                    "path": self.path,
                    "body": raw.decode("utf-8", "replace"),
                }) + "\n")
        try:
            return json.loads(raw) if raw else {}
        except ValueError:
            return {}

    def _json(self, status, value):
        body = json.dumps(value).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def _refuse(self):
        self._json(400, {"error": {"message": "fixture model server",
                                   "type": "invalid_request_error"}})

    def do_GET(self):
        self._body()
        if self.path.split("?")[0] == "/v1/models":
            self._json(200, {"data": [], "has_more": False})
        else:
            self._refuse()

    def do_POST(self):
        req = self._body()
        path = self.path.split("?")[0]
        if path == "/v1/messages/count_tokens":
            self._json(200, {"input_tokens": 10})
        elif path == "/v1/messages" and req.get("stream"):
            text = PLAN if "Answer with only this JSON" in self.raw else ANSWER
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            for event, data in call(COMMAND) if wants_a_call(req) else sse(text):
                self.wfile.write(f"event: {event}\ndata: {json.dumps(data)}\n\n".encode())
                self.wfile.flush()
            self.close_connection = True
        elif path == "/v1/messages":
            text = PLAN if "Answer with only this JSON" in self.raw else ANSWER
            self._json(200, {
                "id": "msg_fixture", "type": "message", "role": "assistant",
                "model": "fixture-model", "content": [{"type": "text", "text": text}],
                "stop_reason": "end_turn", "stop_sequence": None,
                "usage": {"input_tokens": 1, "output_tokens": 5}})
        else:
            self._refuse()

    def log_message(self, *args):
        pass


http.server.ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1])), Handler).serve_forever()
