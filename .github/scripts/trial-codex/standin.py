# SPDX-License-Identifier: GPL-3.0-or-later
"""A stand-in for llama.cpp's llama-server in the trial
(`.github/workflows/trial-codex-local.yml`): it speaks the same two APIs
and refuses the same things as build b13171, but a script takes the place of
the model. So the trial sees whether Codex, the translation (`proxy.py`) and
TermOS's MCP server work together, whatever a small model does.

What it says depends on the model that is asked for:
- `trial/answer`: a sentence;
- `trial/shell`: calls the shell tool (Codex's or TermOS's), then says what
  came back; the command is in $TRIAL_COMMAND;
- `trial/mcp`: the same with TermOS's `list_panes`;
- `trial/silent`: says nothing for $TRIAL_SILENT seconds, not even headers,
  as llama-server does while it reads a long prompt; then a sentence;
- `trial/comments`: the same, but with headers and comments, as TermOS's
  router does.
Any other name follows $TRIAL_SCRIPT (`answer`). A conversation longer than
--ctx-size (four bytes a token) is refused as llama-server refuses it.

Usage: standin.py --port N [--ctx-size N] [--record FILE] [--lenient]
--record writes each request as a JSON line. --lenient takes every request,
also those llama-server refuses. llama-server's other options are ignored, so
TermOS's router can start this in its place (`[models] llama-server`). Its key
is $LLAMA_API_KEY, as for llama-server.
"""

import argparse
import http.server
import json
import os
import threading
import time

COMMAND = "echo trial-$((40 + 2)) > made.txt && cat made.txt"


class Refused(Exception):
    """What llama-server answers with an error: HTTP status, type, message."""

    def __init__(self, message, status=400, kind="invalid_request_error", **more):
        super().__init__(message)
        self.status = status
        self.error = {"code": status, "message": message, "type": kind, **more}


# The conversion of a Responses request, by the rules of llama.cpp's
# tools/server/server-chat.cpp (b13171).

def parts(item, kinds, otherwise):
    out = []
    for part in item["content"]:
        if part.get("type") not in kinds:
            raise Refused(otherwise)
        if part["type"] == "input_image":
            out.append({"type": "image_url", "image_url": {"url": part.get("image_url")}})
        else:
            if not isinstance(part.get("text"), str):
                raise Refused("'Input text' requires 'text'")
            out.append({"type": "text", "text": part["text"]})
    return out


def messages_of(body):
    if "input" not in body:
        raise Refused("'input' is required")
    if body.get("previous_response_id"):
        raise Refused("llama.cpp does not support 'previous_response_id'.")
    out = []
    if "instructions" in body:
        out.append({"role": "system", "content": body["instructions"]})
    if isinstance(body["input"], str):
        return out + [{"role": "user", "content": body["input"]}]
    for item in body["input"]:
        item = dict(item)
        kind, role = item.get("type"), item.get("role")
        last = out[-1] if out and out[-1]["role"] == "assistant" else None
        if isinstance(item.get("content"), str):
            item["content"] = [{"type": "input_text", "text": item["content"]}]
        if isinstance(item.get("content"), list) and role in ("user", "system", "developer"):
            out.append({"role": role, "content": parts(
                item, ("input_text", "input_image"),
                "'type' must be one of 'input_text', 'input_image', or 'input_file'")})
        elif role == "assistant" and kind == "message":
            content = parts(item, ("output_text", "input_text"),
                            "'type' must be one of 'output_text' or 'refusal'")
            if last is not None:
                last.setdefault("content", []).extend(content)
            else:
                out.append({"role": "assistant", "content": content})
        elif kind == "function_call" and all(
                isinstance(item.get(k), str) for k in ("arguments", "call_id", "name")):
            call = {"id": item["call_id"], "type": "function",
                    "function": {"name": item["name"], "arguments": item["arguments"]}}
            if last is None:
                last = {"role": "assistant"}
                out.append(last)
            last.setdefault("tool_calls", []).append(call)
        elif (kind == "function_call_output" and isinstance(item.get("call_id"), str)
              and isinstance(item.get("output"), (str, list))):
            output = item["output"]
            if isinstance(output, list):
                if any(p.get("type") not in ("input_text", "input_image") for p in output):
                    raise Refused("Output of tool call should be 'Input text' or 'Input image'")
                output = "\n".join(p.get("text") or "[a picture]" for p in output)
            out.append({"role": "tool", "tool_call_id": item["call_id"], "content": output})
        elif kind == "reasoning" and isinstance(item.get("summary"), list):
            if not isinstance(item.get("content"), list):
                raise Refused("item['content'] is not an array")
            if not item["content"]:
                raise Refused("item['content'] is empty")
            text = item["content"][0].get("text")
            if last is not None:
                last["reasoning_content"] = text
            else:
                out.append({"role": "assistant", "content": [], "reasoning_content": text})
        else:
            raise Refused("Cannot determine type of 'item'")
    return out


def tools_of(body):
    """The tools the model would see: plain functions only, others are dropped
    without a word to the client."""
    out = []
    for tool in body.get("tools") or []:
        if tool.get("type") == "function":
            out.append(tool.get("function") or tool)
    return out


def template(messages):
    """As the chat templates of Qwen3.5 and others: one system message, at the
    start. llama.cpp answers their errors with 500 or 400."""
    for i, message in enumerate(messages):
        if i and message["role"] in ("system", "developer"):
            raise Refused("System message must be at the beginning.")


def text_of(message):
    content = message.get("content") or ""
    if isinstance(content, str):
        return content
    return "\n".join(p.get("text") or "" for p in content)


def next_step(script, messages, tools):
    """What the "model" does now: (thinking, text, calls)."""
    asked = max((i for i, m in enumerate(messages) if m["role"] == "user"), default=0)
    outputs = [m for m in messages[asked + 1:] if m["role"] == "tool"]
    names = [t.get("name") or "" for t in tools]
    users = sum(m["role"] == "user" for m in messages)
    if script in ("shell", "mcp") and not outputs:
        if script == "mcp":
            found = next((n for n in names if n.endswith("list_panes")), None)
            call = (found, {})
        else:
            command = os.environ.get("TRIAL_COMMAND") or COMMAND
            found = next((n for n in ("exec_command", "run_command", "shell") if n in names), None)
            call = (found, {"cmd" if found == "exec_command" else "command": command})
        if found:
            return "I should use a tool for this.", "", [call]
        return "", f"There is no tool for this among: {', '.join(names) or 'none'}", []
    if outputs:
        said = text_of(outputs[-1]).strip()
        return "That is the answer.", f"The tool said: {said[-1500:]}", []
    return "", f"The stand-in is here. ({len(messages)} messages, {users} of them the user's)", []


class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def send_json(self, status, value, kind="application/json"):
        body = value.encode() if isinstance(value, str) else json.dumps(value).encode()
        self.send_response(status)
        self.send_header("Content-Type", kind)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def allowed(self):
        key = os.environ.get("LLAMA_API_KEY")
        if not key or self.headers.get("Authorization") == f"Bearer {key}":
            return True
        self.send_json(401, {"error": {"code": 401, "message": "Invalid API Key",
                                       "type": "authentication_error"}})
        return False

    def do_GET(self):
        path, s = self.path.split("?")[0], self.server
        if path == "/health":
            self.send_json(200, {"status": "ok"})
        elif not self.allowed():
            return
        elif path == "/v1/models":
            self.send_json(200, {"object": "list", "data": [
                {"id": s.alias, "object": "model", "meta": {"n_ctx": s.context}}]})
        elif path == "/metrics":
            self.send_json(200, "".join(
                f"llamacpp:{name} {value}\n" for name, value in s.counts.items()), "text/plain")
        else:
            self.send_json(404, {"error": {"code": 404, "message": "File Not Found",
                                           "type": "not_found_error"}})

    def do_POST(self):
        raw = self.rfile.read(int(self.headers.get("Content-Length") or 0))
        path, s = self.path.split("?")[0], self.server
        if s.record:
            with s.lock, open(s.record, "a", encoding="utf-8") as f:
                f.write(json.dumps({"method": "POST", "path": path,
                                    "body": raw.decode("utf-8", "replace")}) + "\n")
        if not self.allowed():
            return
        try:
            body = json.loads(raw)
            responses = path == "/v1/responses"
            if not responses and not path.startswith("/v1/chat/completions"):
                raise Refused("File Not Found", 404, "not_found_error")
            try:
                messages = messages_of(body) if responses else body["messages"]
                tools = tools_of(body)
                if not s.lenient:
                    template(messages)
            except Refused:
                if not s.lenient:
                    raise
                # What it would be asked again and again must not be a call.
                messages, tools, body["model"] = [], [], "trial/answer"
            tokens = (len(json.dumps(messages)) + len(json.dumps(tools))) // 4
            if path.endswith("/input_tokens"):
                self.send_json(200, {"input_tokens": tokens})
                return
            if tokens >= s.context:
                raise Refused(
                    f"request ({tokens} tokens) exceeds the available context size ({s.context} "
                    "tokens), try increasing it", kind="exceed_context_size_error",
                    n_prompt_tokens=tokens, n_ctx=s.context)
            model = body.get("model") or ""
            script = model.split("/")[-1] if model.startswith("trial/") else os.environ.get(
                "TRIAL_SCRIPT", "answer")
            self.go(script, messages, tools, tokens, responses, body)
        except Refused as e:
            self.send_json(e.status, {"error": e.error})
        except (ValueError, KeyError, TypeError) as e:
            self.send_json(400, {"error": {"code": 400, "message": repr(e),
                                           "type": "invalid_request_error"}})
        except (BrokenPipeError, ConnectionResetError):
            pass

    def go(self, script, messages, tools, tokens, responses, body):
        s = self.server
        silent = float(os.environ.get("TRIAL_SILENT") or 330)
        if script == "silent":
            time.sleep(silent)
        thinking, text, calls = next_step(script, messages, tools)
        said = (len(thinking) + len(text) + len(json.dumps(calls))) // 4
        with s.lock:
            s.counts["prompt_tokens_total"] += tokens
            s.counts["tokens_predicted_total"] += said
            s.number += 1
            n = s.number
        stream = body.get("stream")
        if stream:
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
        if script == "comments":
            end = time.monotonic() + silent
            while time.monotonic() < end:
                self.wfile.write(b": waiting for the model\n\n")
                self.wfile.flush()
                time.sleep(min(10, max(0.1, end - time.monotonic())))
        usage = (tokens, said)
        if responses:
            events = response_events(n, thinking, text, calls, usage)
            if not stream:
                self.send_json(200, events[-1]["response"])
                return
            for e in events:
                self.wfile.write(f"event: {e['type']}\ndata: {json.dumps(e)}\n\n".encode())
        else:
            chunks = chat_chunks(n, body.get("model"), thinking, text, calls, usage)
            if not stream:
                self.send_json(200, whole_chat(n, body.get("model"), thinking, text, calls, usage))
                return
            for c in chunks:
                self.wfile.write(f"data: {json.dumps(c)}\n\n".encode())
            self.wfile.write(b"data: [DONE]\n\n")
        self.wfile.flush()


def response_events(n, thinking, text, calls, usage):
    """The events of llama.cpp's tools/server/server-task.cpp (b13171)."""
    rid, events, output = f"resp_{n:024}", [], []
    start = {"id": rid, "object": "response", "status": "in_progress"}
    for kind in ("response.created", "response.in_progress"):
        events.append({"type": kind, "response": start})
    done = []
    if thinking:
        item = {"id": f"rs_{n:024}", "type": "reasoning", "summary": [], "encrypted_content": "",
                "content": [{"type": "reasoning_text", "text": thinking}]}
        events.append({"type": "response.output_item.added", "output_index": 0,
                       "item": {**item, "content": [], "status": "in_progress"}})
        events.append({"type": "response.reasoning_text.delta", "output_index": 0,
                       "content_index": 0, "delta": thinking, "item_id": item["id"]})
        done.append(item)
    if text:
        mid, at = f"msg_{n:024}", len(done)
        part = {"type": "output_text", "annotations": [], "logprobs": [], "text": text}
        item = {"type": "message", "status": "completed", "id": mid, "role": "assistant",
                "content": [part]}
        where = {"item_id": mid, "output_index": at, "content_index": 0}
        events.append({"type": "response.output_item.added", "output_index": at,
                       "item": {**item, "content": [], "status": "in_progress"}})
        events.append({"type": "response.content_part.added", **where,
                       "part": {"type": "output_text", "text": ""}})
        events.append({"type": "response.output_text.delta", **where, "delta": text})
        done.append(item)
    for i, (name, args) in enumerate(calls):
        item = {"id": f"fc_{n:016}{i:08}", "type": "function_call", "status": "completed",
                "arguments": json.dumps(args), "call_id": f"call_{n:016}{i:08}", "name": name}
        events.append({"type": "response.output_item.added", "output_index": len(done),
                       "item": {**item, "arguments": "", "status": "in_progress"}})
        events.append({"type": "response.function_call_arguments.delta", "item_id": item["id"],
                       "output_index": len(done), "delta": item["arguments"]})
        done.append(item)
    for i, item in enumerate(done):
        events.append({"type": "response.output_item.done", "output_index": i, "item": item})
        output.append(item)
    read, said = usage
    events.append({"type": "response.completed", "response": {
        "id": rid, "object": "response", "created_at": int(time.time()), "status": "completed",
        "output": output, "usage": {
            "input_tokens": read, "output_tokens": said, "total_tokens": read + said,
            "input_tokens_details": {"cached_tokens": 0}}}})
    return events


def message_of(n, thinking, text, calls):
    out = {"role": "assistant", "content": text}
    if thinking:
        out["reasoning_content"] = thinking
    if calls:
        out["tool_calls"] = [{"index": i, "id": f"call_{n}_{i}", "type": "function",
                              "function": {"name": name, "arguments": json.dumps(args)}}
                             for i, (name, args) in enumerate(calls)]
    return out


def chat_chunks(n, model, thinking, text, calls, usage):
    base = {"id": f"chatcmpl-{n}", "object": "chat.completion.chunk", "created": int(time.time()),
            "model": model}
    end = "tool_calls" if calls else "stop"
    whole = message_of(n, thinking, text, calls)
    return [
        {**base, "choices": [{"index": 0, "finish_reason": None, "delta": whole}]},
        {**base, "choices": [{"index": 0, "finish_reason": end, "delta": {}}]},
        {**base, "choices": [], "usage": counted(usage)},
    ]


def whole_chat(n, model, thinking, text, calls, usage):
    return {"id": f"chatcmpl-{n}", "object": "chat.completion", "created": int(time.time()),
            "model": model, "usage": counted(usage), "choices": [{
                "index": 0, "finish_reason": "tool_calls" if calls else "stop",
                "message": message_of(n, thinking, text, calls)}]}


def counted(usage):
    return {"prompt_tokens": usage[0], "completion_tokens": usage[1],
            "total_tokens": sum(usage), "prompt_tokens_details": {"cached_tokens": 0}}


def serve(port=0, context=32768, alias="trial/answer", record=None, lenient=False):
    """The stand-in on a port of 127.0.0.1, not yet begun."""
    s = http.server.ThreadingHTTPServer(("127.0.0.1", port), Handler)
    s.daemon_threads = True
    s.context, s.alias, s.record, s.lenient = context, alias, record, lenient
    s.lock, s.number = threading.Lock(), 0
    s.counts = {"prompt_tokens_total": 0, "tokens_predicted_total": 0}
    return s


if __name__ == "__main__":
    p = argparse.ArgumentParser(allow_abbrev=False)
    p.add_argument("--port", type=int, required=True)
    p.add_argument("--ctx-size", type=int, default=32768)
    p.add_argument("--alias", default="trial/answer")
    p.add_argument("--record")
    p.add_argument("--lenient", action="store_true")
    a, _ = p.parse_known_args()
    print(f"stand-in: listening on 127.0.0.1:{a.port}", flush=True)
    serve(a.port, a.ctx_size, a.alias, a.record, a.lenient).serve_forever()
