# SPDX-License-Identifier: GPL-3.0-or-later
"""The translation of the trial (`.github/workflows/trial-codex-local.yml`):
what TermOS's model router would have to do so that Codex CLI works on a
local model. It stands between Codex and llama.cpp's llama-server, both of
which speak OpenAI's Responses API, but not the same parts of it.

What goes to the model:
- developer and system messages at the start become one system message;
  later ones become user messages with a note, since many chat templates
  take one system message only, and only at the start;
- a `namespace` of tools (an MCP server) becomes plain functions,
  `mcp__termos__list_panes`; a `custom` tool becomes a function with one
  text, `input`; what OpenAI's own servers would run is left out;
- earlier calls and their outputs get the same names; kinds of items that
  llama-server refuses are left out.

What comes back:
- calls get their namespace, or their `custom` form, back;
- while the model loads or reads, `response.in_progress` comes every few
  seconds: Codex gives up after 300 s without an event, and a comment does
  not count as one;
- errors come as `response.failed`, a full context as
  `context_length_exceeded`, which is what Codex knows.

Python's standard library only. The functions `request` and `Answers` do
the translation; `check.py` tests them.

Usage: proxy.py PORT UPSTREAM [LOG.jsonl]
UPSTREAM is llama-server's address without `/v1`; its key is taken from
$TRIAL_UPSTREAM_KEY.
"""

import http.client
import http.server
import json
import os
import queue
import socket
import sys
import threading
import time
import urllib.parse

# How long the model may be silent before Codex gets a sign of life, and how
# often after that. Until then an error keeps its own HTTP status. The same
# times as in TermOS's router.
FIRST = 5
EVERY = 15

NOTE = "[A note from the program you run in, not from the user:]\n"


def texts(content):
    """The texts of a message's content."""
    if isinstance(content, str):
        return [content]
    return [part.get("text") or "" for part in content or [] if isinstance(part, dict)]


def flat(namespace, name):
    """The one name of a tool in a namespace. Plain functions have none, or
    `functions`."""
    return name if namespace in (None, "", "functions") else f"{namespace}__{name}"


def as_function(tool, name, names, namespace, notes):
    """`tool` as a function called `name`, or None; `names` remembers what it
    was."""
    kind = tool.get("type")
    if kind == "function":
        out = {"type": "function", "name": name, "description": tool.get("description") or "",
               "strict": bool(tool.get("strict")),
               "parameters": tool.get("parameters") or {"type": "object", "properties": {}}}
    elif kind == "custom":
        # Its grammar is lost: the model only reads about it.
        form = (tool.get("format") or {}).get("definition")
        about = tool.get("description") or ""
        if form:
            about += "\n\nThe input has to follow this grammar:\n" + form
        out = {"type": "function", "name": name, "description": about, "strict": False,
               "parameters": {"type": "object", "properties": {"input": {"type": "string"}},
                              "required": ["input"]}}
    else:
        notes.append(f"tool left out: {kind} {tool.get('name') or ''}".strip())
        return None
    if name in names:
        notes.append(f"two tools are called {name}: the second is left out")
        return None
    names[name] = (namespace, tool.get("name"), kind)
    return out


def tools_of(tools, names, notes):
    """Codex's tools as plain functions, and a line about each namespace."""
    out, about = [], []
    for tool in tools or []:
        if tool.get("type") == "namespace":
            space = tool.get("name")
            for member in tool.get("tools") or []:
                out.append(as_function(member, flat(space, member.get("name")), names, space, notes))
            words = (tool.get("description") or "").strip()
            if words and flat(space, "x") != "x":
                about.append(f"Tools whose names begin with `{space}__`: {words}")
        else:
            out.append(as_function(tool, tool.get("name"), names, None, notes))
    return [t for t in out if t], about


def output_of(output):
    """The output of a call as llama-server takes it: a text, or texts and
    pictures."""
    if isinstance(output, str):
        return output
    parts = []
    for part in output or []:
        if part.get("type") == "input_image" and isinstance(part.get("image_url"), str):
            parts.append({"type": "input_image", "image_url": part["image_url"]})
        else:
            parts.append({"type": "input_text", "text": part.get("text") or json.dumps(part)})
    return parts


def items_of(items, notes):
    """Codex's input items as those llama-server knows."""
    first, out = [], []
    for item in items:
        kind = item.get("type") or ("message" if "role" in item else None)
        if kind == "message":
            role = item.get("role")
            if role in ("developer", "system"):
                text = "\n".join(texts(item.get("content")))
                if not out:
                    first.append(text)
                    continue
                notes.append("a later developer message became a user message")
                item = {"role": "user", "content": [{"type": "input_text", "text": NOTE + text}]}
                role = "user"
            content = [p for p in item.get("content") or []
                       if p.get("type") in ("input_text", "output_text", "input_image")]
            if role == "assistant":
                content = [{"type": "output_text", "text": p.get("text") or ""} for p in content]
            out.append({"type": "message", "role": role, "content": content})
        elif kind == "function_call":
            out.append({"type": "function_call", "call_id": item.get("call_id"),
                        "name": flat(item.get("namespace"), item.get("name")),
                        "arguments": item.get("arguments") or "{}"})
        elif kind == "custom_tool_call":
            out.append({"type": "function_call", "call_id": item.get("call_id"),
                        "name": flat(item.get("namespace"), item.get("name")),
                        "arguments": json.dumps({"input": item.get("input") or ""})})
        elif kind in ("function_call_output", "custom_tool_call_output"):
            out.append({"type": "function_call_output", "call_id": item.get("call_id"),
                        "output": output_of(item.get("output"))})
        elif kind == "reasoning" and any(texts(item.get("content"))):
            out.append({"type": "reasoning", "summary": [], "encrypted_content": "",
                        "content": [{"type": "reasoning_text",
                                     "text": "\n".join(texts(item["content"]))}]})
        else:
            notes.append(f"item left out: {kind}")
    return first, out


def request(body):
    """Codex's request as llama-server's; the names of the tools as Codex knows
    them; and what was changed, for the log."""
    names, notes = {}, []
    body = dict(body)
    items = body.get("input") or []
    if isinstance(items, str):
        items = [{"type": "message", "role": "user",
                  "content": [{"type": "input_text", "text": items}]}]
    # Some models get their tools as an item of the conversation.
    more = [t for i in items if i.get("type") == "additional_tools" for t in i.get("tools") or []]
    items = [i for i in items if i.get("type") != "additional_tools"]
    tools, about = tools_of((body.get("tools") or []) + more, names, notes)
    first, rest = items_of(items, notes)
    if body.get("instructions"):
        first.insert(0, body.pop("instructions"))
    first = [t for t in first + about if t.strip()]
    if len(first) > 1:
        notes.append(f"{len(first)} system texts became one")
    system = [{"type": "message", "role": "system",
               "content": [{"type": "input_text", "text": "\n\n".join(first)}]}]
    out = {"model": body.get("model"), "stream": True,
           "input": (system if first else []) + rest, "store": False}
    if tools:
        out["tools"] = tools
        out["tool_choice"] = body.get("tool_choice") or "auto"
    for key in ("max_output_tokens", "temperature", "top_p", "parallel_tool_calls", "text"):
        if body.get(key) is not None:
            out[key] = body[key]
    effort = (body.get("reasoning") or {}).get("effort")
    if effort:
        out["reasoning"] = {"effort": effort}
    return out, names, notes


def failure(status, text):
    """llama-server's error in the words Codex knows: code and message."""
    try:
        error = json.loads(text)
        error = error.get("error", error)
    except ValueError:
        error = {"message": text[:2000]}
    if not isinstance(error, dict):
        error = {"message": str(error)}
    message = str(error.get("message") or f"the model server answered {status}")
    if error.get("type") == "exceed_context_size_error":
        return "context_length_exceeded", message
    # `invalid_prompt` is not tried again, any other code is.
    refused = 400 <= status < 500 or error.get("type") == "invalid_request_error"
    return ("invalid_prompt" if refused else "server_error"), message


class Answers:
    """llama-server's events as Codex's, for one request."""

    def __init__(self, names):
        self.names = names
        self.id = "resp_trial"
        self.ended = False
        self.calls = []
        self.usage = None

    def item(self, item):
        if item.get("type") != "function_call":
            return item
        space, name, kind = self.names.get(item.get("name"), (None, item.get("name"), "function"))
        item = {**item, "name": name}
        if space:
            item["namespace"] = space
        if kind != "custom":
            return item
        text = item.pop("arguments", "") or ""
        try:
            text = json.loads(text)["input"]
        except (ValueError, KeyError, TypeError):
            pass
        return {**item, "type": "custom_tool_call", "input": text}

    def event(self, data):
        """One event, or None when Codex has no use for it."""
        kind = data.get("type")
        if kind is None and "error" in data:
            code, message = failure(500, json.dumps(data))
            return self.failed(code, message)
        response = data.get("response")
        if isinstance(response, dict) and response.get("id"):
            self.id = response["id"]
        if kind in ("response.output_item.added", "response.output_item.done"):
            data = {**data, "item": self.item(data.get("item") or {})}
            if kind.endswith("done") and "call_id" in data["item"]:
                self.calls.append(flat(data["item"].get("namespace"), data["item"].get("name")))
        elif kind in ("response.completed", "response.incomplete"):
            self.ended = True
            response = {**(response or {}), "id": self.id}
            response["output"] = [self.item(i) for i in response.get("output") or []]
            self.usage = response.get("usage")
            data = {**data, "response": response}
        elif kind == "response.failed":
            self.ended = True
        return data

    def waiting(self):
        return {"type": "response.in_progress",
                "response": {"id": self.id, "object": "response", "status": "in_progress"}}

    def failed(self, code, message):
        self.ended = True
        return {"type": "response.failed", "response": {
            "id": self.id, "object": "response", "status": "failed",
            "error": {"code": code, "message": message}}}


def sse(lines):
    """The JSON of each event in a stream of lines. Comments are skipped."""
    data = []
    for raw in lines:
        line = raw.decode("utf-8", "replace").rstrip("\r\n")
        if line.startswith("data:"):
            data.append(line[5:].lstrip())
        elif not line and data:
            text, data = "\n".join(data), []
            if text != "[DONE]":
                yield json.loads(text)
    if data and data != ["[DONE]"]:
        yield json.loads("\n".join(data))


class Proxy(http.server.ThreadingHTTPServer):
    """The proxy on a port of 127.0.0.1. `upstream` and `key` may change while
    it runs."""

    daemon_threads = True

    def __init__(self, port, upstream, key=None, log=None, bodies=None):
        super().__init__(("127.0.0.1", port), Handler)
        self.upstream, self.key, self.log, self.bodies = upstream, key, log, bodies
        self.lock = threading.Lock()
        self.count = 0
        # What is in the log.
        self.entries = []

    @property
    def url(self):
        return f"http://127.0.0.1:{self.server_address[1]}"

    def begin(self):
        threading.Thread(target=self.serve_forever, daemon=True).start()
        return self

    def note(self, entry):
        with self.lock:
            self.entries.append(entry)
            if self.log:
                with open(self.log, "a", encoding="utf-8") as f:
                    f.write(json.dumps(entry) + "\n")

    def keep(self, body):
        """The number of this request, and its body in the folder for them."""
        with self.lock:
            self.count += 1
            n = self.count
        if self.bodies:
            with open(os.path.join(self.bodies, f"{n:04}.json"), "w", encoding="utf-8") as f:
                json.dump(body, f, indent=1)
        return n


class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def answer(self, status, value):
        body = json.dumps(value).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def to_model(self):
        at = urllib.parse.urlsplit(self.server.upstream)
        return http.client.HTTPConnection(at.hostname, at.port, timeout=3600)

    def headers_up(self):
        out = {"Content-Type": "application/json"}
        if self.server.key:
            out["Authorization"] = f"Bearer {self.server.key}"
        return out

    def do_GET(self):
        up = self.to_model()
        try:
            up.request("GET", self.path, headers=self.headers_up())
            got = up.getresponse()
            body = got.read()
            self.send_response(got.status)
            self.send_header("Content-Type", got.getheader("Content-Type") or "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        except OSError as e:
            self.answer(502, {"error": {"code": "server_error", "message": str(e)}})
        finally:
            up.close()

    def do_POST(self):
        raw = self.rfile.read(int(self.headers.get("Content-Length") or 0))
        if self.path.split("?")[0] != "/v1/responses":
            self.answer(404, {"error": {"code": "not_found", "message": f"no {self.path} here"}})
            return
        try:
            asked = json.loads(raw)
            body, names, notes = request(asked)
        except (ValueError, KeyError, TypeError, AttributeError) as e:
            self.server.note({"error": f"cannot translate: {e!r}", "bytes": len(raw)})
            self.answer(400, {"error": {"code": "invalid_prompt",
                                        "message": f"the proxy cannot translate this: {e!r}"}})
            return
        entry = {"n": self.server.keep(asked), "at": round(time.time(), 1), "bytes": len(raw),
                 "tools": len(names), "changes": notes}
        self.pass_on(json.dumps(body).encode(), Answers(names), entry)
        self.server.note(entry)

    def pass_on(self, body, answers, entry):
        """Sends the request and passes the answer on as it comes."""
        news = queue.Queue()
        up = self.to_model()

        def read():
            try:
                up.request("POST", "/v1/responses", body, self.headers_up())
                got = up.getresponse()
                if got.status != 200:
                    news.put(("refused", (got.status, got.read().decode("utf-8", "replace"))))
                    return
                news.put(("begun", None))
                for data in sse(got):
                    news.put(("event", data))
                news.put(("end", None))
            except Exception as e:  # any failure is an answer to Codex
                news.put(("lost", f"{type(e).__name__}: {e}"))

        began = time.monotonic()
        threading.Thread(target=read, daemon=True).start()
        streaming, first, waits = False, None, 0

        def send(event):
            nonlocal streaming
            if not streaming:
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Cache-Control", "no-store")
                self.end_headers()
                streaming = True
            self.wfile.write(f"event: {event['type']}\ndata: {json.dumps(event)}\n\n".encode())
            self.wfile.flush()

        try:
            while not answers.ended:
                try:
                    what, value = news.get(timeout=EVERY if streaming else FIRST)
                except queue.Empty:
                    waits += 1
                    send(answers.waiting())
                    continue
                if what == "event":
                    event = answers.event(value)
                    if event:
                        first = first or time.monotonic() - began
                        send(event)
                        if event["type"] == "response.failed":
                            entry["error"] = event["response"].get("error")
                elif what == "refused":
                    code, message = failure(*value)
                    entry["status"], entry["error"] = value[0], {"code": code, "message": message}
                    if streaming:
                        send(answers.failed(code, message))
                    else:
                        # A full context is a 400 for Codex, too.
                        status = 400 if code != "server_error" else value[0]
                        self.answer(status, {"error": {"code": code, "message": message,
                                                       "type": "invalid_request_error"}})
                    break
                elif what in ("lost", "end"):
                    message = value or "the model server ended before its answer did"
                    entry["error"] = {"code": "server_error", "message": message}
                    send(answers.failed("server_error", message))
        except (BrokenPipeError, ConnectionResetError):
            entry["gone"] = "Codex closed the connection"
        finally:
            # llama-server stops when nobody listens any more.
            try:
                if up.sock:
                    up.sock.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
            up.close()
        entry.update(seconds=round(time.monotonic() - began, 1), signs_of_life=waits,
                     first_event=round(first, 1) if first else None, calls=answers.calls,
                     usage=answers.usage)


if __name__ == "__main__":
    print(f"proxy: 127.0.0.1:{sys.argv[1]} -> {sys.argv[2]}", flush=True)
    Proxy(int(sys.argv[1]), sys.argv[2].rstrip("/"), os.environ.get("TRIAL_UPSTREAM_KEY"),
          sys.argv[3] if len(sys.argv) > 3 else None).serve_forever()
