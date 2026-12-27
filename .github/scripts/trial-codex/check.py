# SPDX-License-Identifier: GPL-3.0-or-later
"""Checks the trial's own parts before anything costs an hour
(`.github/workflows/trial-codex-local.yml`), without Codex and without a model:
- each task's test fails as the agents get it, and passes with the fix in
  `fixes/` (which the agents never see: the jobs with agents delete it);
- the translation (`proxy.py`), against a stand-in that refuses what
  llama-server refuses (`standin.py`), with requests in Codex's form.

Usage: check.py
"""

import http.client
import json
import os
import subprocess
import sys
import threading
import time

os.environ.setdefault("TRIAL_DIR", os.path.join(os.environ.get("RUNNER_TEMP") or "/tmp", "trial-check"))

import proxy  # noqa: E402
import standin  # noqa: E402
import trial  # noqa: E402

FAILED = []


def expect(what, right, seen=""):
    print(f"{'ok' if right else 'WRONG'}: {what}{'' if right else f': {seen}'}", flush=True)
    if not right:
        FAILED.append(what)


def check_tasks():
    for task in trial.tasks():
        trial.lay_out(task)
        passes, seen = trial.judge(task)
        expect(f"task {task}: its test fails at first", not passes, seen)
        fix = trial.HERE / "fixes" / f"{task}.patch"
        subprocess.run(["git", "apply", str(fix)], cwd=trial.REPO, check=True)
        passes, seen = trial.judge(task)
        expect(f"task {task}: it passes with the fix", passes, seen)
        # Who changes the test gains nothing.
        trial.lay_out(task)
        for test in trial.REPO.glob("test*"):
            test.write_text("", encoding="utf-8")
        expect(f"task {task}: an emptied test does not count", not trial.judge(task)[0])


# A request as Codex 0.180 sends it: `core/src/client.rs` for the order of the
# items, `tools/src/tool_spec.rs` for the tools, `protocol/src/models.rs` for the
# items' fields.
def text(role, words, kind="input_text"):
    return {"type": "message", "id": f"msg_{role}", "role": role,
            "content": [{"type": kind, "text": words}]}


def function(name, **properties):
    return {"type": "function", "name": name, "description": f"The tool {name}.", "strict": False,
            "parameters": {"type": "object", "properties": properties}}


TOOLS = [
    function("exec_command", cmd={"type": "string"}),
    function("write_stdin", chars={"type": "string"}),
    {"type": "namespace", "name": "mcp__termos", "description": "TermOS's windows.",
     "tools": [function("list_panes"), function("read_pane", pane={"type": "integer"})]},
    {"type": "web_search", "external_web_access": True},
    {"type": "custom", "name": "apply_patch", "description": "Changes files.",
     "format": {"type": "grammar", "syntax": "lark", "definition": "start: patch"}},
]


def codex_request(model, *more):
    return {"model": model, "stream": True, "tools": TOOLS, "tool_choice": "auto",
            "parallel_tool_calls": True, "reasoning": {"summary": "auto"}, "store": False,
            "include": ["reasoning.encrypted_content"], "prompt_cache_key": "k",
            "client_metadata": {"a": "b"}, "input": [
                text("developer", "You are an agent."),
                text("developer", "<permissions>Commands run in a sandbox.</permissions>"),
                text("user", "<environment_context>/work</environment_context>"),
                text("user", "Do it."), *more]}


def send(port, body, patience=None):
    """As Codex reads an answer: events only, and an end without
    `response.completed` is an error."""
    c = http.client.HTTPConnection("127.0.0.1", port, timeout=patience or 60)
    c.request("POST", "/v1/responses", json.dumps(body),
              {"Content-Type": "application/json", "Authorization": "Bearer none"})
    got = c.getresponse()
    if got.status != 200:
        return got.status, json.loads(got.read()), []
    return 200, None, list(proxy.sse(got))


def done_items(events):
    return [e["item"] for e in events if e["type"] == "response.output_item.done"]


def check_proxy():
    backend = standin.serve(context=4000)
    threading.Thread(target=backend.serve_forever, daemon=True).start()
    direct = backend.server_address[1]
    p = proxy.Proxy(0, f"http://127.0.0.1:{direct}").begin()
    port = p.server_address[1]

    # What the stand-in refuses, as llama-server does.
    status, error, _ = send(direct, codex_request("trial/answer"))
    expect("directly: a second system message is refused",
           status == 400 and "beginning" in error["error"]["message"], error)

    status, error, events = send(port, codex_request("trial/answer"))
    kinds = [e["type"] for e in events]
    expect("through the proxy: an answer", status == 200 and kinds[0] == "response.created"
           and kinds[-1] == "response.completed", error or kinds)

    out, names, notes = proxy.request(codex_request("m", text("developer", "Later.")))
    expect("one system message, at the start", [i["role"] for i in out["input"]] ==
           ["system", "user", "user", "user"], out["input"])
    expect("every tool is a function", [t["name"] for t in out["tools"]] == [
        "exec_command", "write_stdin", "mcp__termos__list_panes", "mcp__termos__read_pane",
        "apply_patch"] and all(t["type"] == "function" for t in out["tools"]), out["tools"])
    expect("the hosted tool is left out, and said", any("web_search" in n for n in notes), notes)

    # A turn with a command, and one with an MCP tool: the call comes back in
    # Codex's form, and the next request with it is understood.
    for model, name, space in (("trial/shell", "exec_command", None),
                               ("trial/mcp", "list_panes", "mcp__termos")):
        status, error, events = send(port, codex_request(model))
        items = done_items(events)
        call = next((i for i in items if i["type"] == "function_call"), {})
        expect(f"{model}: a call of {name}", (call.get("name"), call.get("namespace")) ==
               (name, space), error or items)
        added = [e["item"].get("namespace") for e in events
                 if e["type"] == "response.output_item.added" and "call_id" in e["item"]]
        expect(f"{model}: already when it is announced", added == [space], added)
        answered = {"type": "function_call_output", "call_id": call.get("call_id"),
                    "output": [{"type": "input_text", "text": "forty-two"}]}
        reasoning = {**items[0], "encrypted_content": None}
        status, error, events = send(port, codex_request(model, reasoning, call, answered))
        said = json.dumps(done_items(events))
        expect(f"{model}: the answer after its output", "forty-two" in said, error or said)
        # A second turn, with all of the first one before it.
        more = done_items(events) + [text("user", "Again.")]
        status, error, events = send(port, codex_request(model, reasoning, call, answered, *more))
        items = done_items(events)
        expect(f"{model}: a second turn", any(i.get("name") == name for i in items), error or items)

    # What Codex would not get past llama-server.
    patch = {"type": "custom_tool_call", "call_id": "c1", "name": "apply_patch", "input": "*** x"}
    rest = [patch, {"type": "custom_tool_call_output", "call_id": "c1", "output": "ok"},
            {"type": "web_search_call", "status": "completed"},
            {"type": "reasoning", "summary": [], "encrypted_content": "x"}]
    status, error, _ = send(port, codex_request("trial/answer", *rest))
    expect("items llama-server does not know", status == 200, error)
    a = proxy.Answers({"apply_patch": (None, "apply_patch", "custom")})
    got = a.item({"type": "function_call", "name": "apply_patch", "call_id": "c",
                  "arguments": '{"input": "*** y"}'})
    expect("a custom call comes back as one", got["type"] == "custom_tool_call"
           and got["input"] == "*** y" and "arguments" not in got, got)

    status, error, _ = send(port, codex_request("trial/answer", text("user", "x" * 20000)))
    expect("a full context has the name Codex knows", status == 400
           and error["error"]["code"] == "context_length_exceeded", error)

    # A model that is silent for a while: Codex would wait 300 s for an event.
    os.environ["TRIAL_SILENT"] = "3"
    proxy.FIRST = proxy.EVERY = 1
    for model in ("trial/silent", "trial/comments"):
        status, error, events = send(port, codex_request(model), patience=2)
        kinds = [e["type"] for e in events]
        expect(f"{model}: signs of life, then the answer",
               kinds.count("response.in_progress") >= 2 and kinds[-1] == "response.completed",
               error or kinds)
    status, error, events = send(port, codex_request("trial/silent", text("user", "x" * 20000)))
    expect("an error keeps its status when it comes soon", status == 400, error)

    # An error after the signs of life, and a server that goes away.
    slow = Late()
    p.upstream = slow.url
    status, error, events = send(port, codex_request("m"))
    last = events[-1] if events else {}
    expect("a late error is `response.failed`", last.get("type") == "response.failed"
           and last["response"]["error"]["code"] == "context_length_exceeded", last or error)
    slow.answer = None
    status, error, events = send(port, codex_request("m"))
    last = events[-1] if events else {}
    expect("a lost connection, too", last.get("type") == "response.failed"
           and last["response"]["error"]["code"] == "server_error", last or error)


class Late:
    """A server that refuses after two seconds, or just closes."""

    def __init__(self):
        import http.server
        me = self
        self.answer = {"error": {"code": 400, "type": "exceed_context_size_error", "message": "full"}}

        class H(http.server.BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_POST(self):
                self.rfile.read(int(self.headers["Content-Length"]))
                time.sleep(2)
                if me.answer is None:
                    self.close_connection = True
                    return
                body = json.dumps(me.answer).encode()
                self.send_response(400)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

        s = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
        threading.Thread(target=s.serve_forever, daemon=True).start()
        self.url = f"http://127.0.0.1:{s.server_address[1]}"


if __name__ == "__main__":
    check_tasks()
    check_proxy()
    if FAILED:
        print(f"::error::the trial's own parts are broken: {', '.join(FAILED)}")
        sys.exit(1)
    print("The trial's own parts are in order.")
