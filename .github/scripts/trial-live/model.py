# SPDX-License-Identifier: GPL-3.0-or-later
"""A stand-in model for one case of the trial: Anthropic's Messages API and
OpenAI's Responses API, each answer from the case's script. What a program sent
is kept: whether a message came into the turn at work is only seen here.

A step of a script is `("say", text)`, `("run", command)`, `("tool", name, input)`,
`("slow", seconds, text)` or `("limit", seconds)`: the plan's limit is reached, which
resets so late. When the script is over it says "done".
"""

import http.server
import json
import threading
import time


def texts(value):
    """Every text in a message, in order."""
    if isinstance(value, str):
        return [value]
    if isinstance(value, list):
        return [t for v in value for t in texts(v)]
    if isinstance(value, dict):
        return [t for k in ("text", "content", "output") if k in value for t in texts(value[k])]
    return []


def anthropic(step):
    kind = step[0]
    if kind in ("run", "tool"):
        name, given = ("Bash", {"command": step[1], "description": "A step", **(step[2] if len(step) > 2 else {})}) \
            if kind == "run" else step[1:3]
        block = {"type": "tool_use", "id": f"toolu_{time.time_ns()}", "name": name, "input": {}}
        delta, why = {"type": "input_json_delta", "partial_json": json.dumps(given)}, "tool_use"
    else:
        block, delta, why = {"type": "text", "text": ""}, {"type": "text_delta", "text": step[-1]}, "end_turn"
    return [
        {"type": "message_start", "message": {
            "id": f"msg_{time.time_ns()}", "type": "message", "role": "assistant", "model": "fixture-model",
            "content": [], "stop_reason": None, "stop_sequence": None,
            "usage": {"input_tokens": 7, "output_tokens": 1}}},
        {"type": "content_block_start", "index": 0, "content_block": block},
        {"type": "content_block_delta", "index": 0, "delta": delta},
        {"type": "content_block_stop", "index": 0},
        {"type": "message_delta", "delta": {"stop_reason": why, "stop_sequence": None}, "usage": {"output_tokens": 5}},
        {"type": "message_stop"},
    ]


def openai(step, tools):
    n = time.time_ns()
    if step[0] in ("run", "tool"):
        if step[0] == "tool":
            name, given = step[1:3]
        else:
            # Its name for a command depends on the model that it believes in.
            name = next((t for t in ("exec_command", "shell_command", "shell") if t in tools), "exec_command")
            more = step[2] if len(step) > 2 else {}
            key = "cmd" if name == "exec_command" else "command"
            given = {key: ["sh", "-c", step[1]] if name == "shell" else step[1], **more}
        item = {"id": f"fc_{n}", "type": "function_call", "status": "completed",
                "arguments": json.dumps(given), "call_id": f"call_{n}", "name": name}
        first = {**item, "arguments": ""}
    else:
        item = {"id": f"msg_{n}", "type": "message", "status": "completed", "role": "assistant",
                "content": [{"type": "output_text", "annotations": [], "text": step[-1]}]}
        first = {**item, "content": []}
    start = {"id": f"resp_{n}", "object": "response", "status": "in_progress"}
    return [
        {"type": "response.created", "response": start},
        {"type": "response.output_item.added", "output_index": 0, "item": first},
        {"type": "response.output_item.done", "output_index": 0, "item": item},
        {"type": "response.completed", "response": {
            **start, "status": "completed", "output": [item],
            "usage": {"input_tokens": 7, "output_tokens": 5, "total_tokens": 12,
                      "input_tokens_details": {"cached_tokens": 0}, "output_tokens_details": {"reasoning_tokens": 0}}}},
    ]


class Model:
    def __init__(self, script):
        self.script, self.asked, self.began, self.lock = list(script), [], time.monotonic(), threading.Lock()
        model = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def json(self, status, value, headers=()):
                body = json.dumps(value).encode()
                self.send_response(status)
                for name, text in headers:
                    self.send_header(name, str(text))
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def do_GET(self):
                self.json(200, {"data": [], "models": [], "has_more": False})

            def do_POST(self):
                raw = self.rfile.read(int(self.headers.get("Content-Length") or 0))
                try:
                    body = json.loads(raw or b"{}")
                except ValueError:
                    return self.json(400, {"error": {"type": "invalid_request_error", "message": "not JSON"}})
                path = self.path.split("?")[0]
                if path.endswith("/count_tokens"):
                    return self.json(200, {"input_tokens": 10})
                claude = path.endswith("/messages")
                if not claude and not path.endswith("/responses"):
                    return self.json(404, {"error": {"message": "not here", "type": "invalid_request_error"}})
                tools = [t.get("name") for t in body.get("tools") or []]
                said = body.get("messages" if claude else "input") or []
                # Small things beside the conversation have no tools.
                step = model.next(tools, said) if tools else ("say", "ok")
                if step[0] == "limit":
                    at = int(time.time()) + (step[1] if len(step) > 1 else 3600)
                    if claude:
                        unified = "anthropic-ratelimit-unified-"
                        return self.json(429, {"type": "error", "error": {
                            "type": "rate_limit_error", "message": "This request would exceed your account's rate limit."}}, [
                            (unified + "status", "rejected"), (unified + "reset", at),
                            (unified + "representative-claim", "five_hour"),
                            (unified + "5h-status", "rejected"), (unified + "5h-reset", at),
                            (unified + "5h-utilization", "1.0")])
                    return self.json(429, {"error": {
                        "type": "usage_limit_reached", "message": "The usage limit has been reached",
                        "plan_type": "plus", "resets_at": at}}, [
                        ("x-codex-primary-used-percent", 100), ("x-codex-primary-window-minutes", 300),
                        ("x-codex-primary-reset-at", at), ("x-codex-secondary-used-percent", 40),
                        ("x-codex-secondary-window-minutes", 10080), ("x-codex-secondary-reset-at", at + 99999)])
                events = anthropic(step) if claude else openai(step, tools)
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.end_headers()
                try:
                    for i, e in enumerate(events):
                        if step[0] == "slow" and i == 2:
                            time.sleep(step[1])
                        self.wfile.write(f"event: {e['type']}\ndata: {json.dumps(e)}\n\n".encode())
                        self.wfile.flush()
                except OSError:
                    model.note("the program hung up on the model")
                self.close_connection = True

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.port = self.server.server_address[1]
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def note(self, what):
        with self.lock:
            self.asked.append((time.monotonic() - self.began, None, what))

    def next(self, tools, said):
        with self.lock:
            step = self.script.pop(0) if self.script else ("say", "done")
            self.asked.append((time.monotonic() - self.began, tools, said))
            return step

    def requests(self):
        """Of each request: when, and the texts of its last messages."""
        with self.lock:
            return list(self.asked)

    def saw(self, words):
        """In which request (from 1) these words were first."""
        at = 0
        for _, tools, said in self.requests():
            if tools is None:
                continue
            at += 1
            if any(words in t for m in said for t in texts(m)):
                return at
        return None
