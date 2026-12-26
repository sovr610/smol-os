#!/usr/bin/env python3
"""A stand-in for llama-server and other OpenAI-compatible servers.

It takes llama-server's arguments (--port, --api-key or LLAMA_API_KEY,
--alias, anything else is kept), checks the key, and answers /health, /v1/models,
/v1/chat/completions (streamed or not) and its /input_tokens, and
/v1/embeddings, saying which model it serves and the arguments it was started
with.

`<the model's file>.fake`, a JSON object, makes it behave otherwise:
  memory  the longest context it gets its memory for: with a longer one it
          says so as llama.cpp does, and ends
  killed  the same, but the system ends it
  dies    it writes this and ends
  loads   seconds until it listens
  maps    MiB of a file it has in memory, as a model's weights
  crashes ends at the first question after its first start
  reads   seconds until it answers a chat, as for a long prompt
  limit   the longest prompt in bytes; a longer one is refused
With `--mute` it takes connections and says nothing.
Every start is a line with its arguments in `<the model's file>.starts`.
"""
import json
import mmap
import os
import signal
import socket
import socketserver
import sys
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

args = sys.argv[1:]


def opt(name, default=None):
    return args[args.index(name) + 1] if name in args else default


PORT = int(opt("--port"))
KEY = opt("--api-key", os.environ.get("LLAMA_API_KEY", ""))
ALIAS = opt("--alias", "fake")
MODEL = opt("--model", "")
CONTEXT = int(opt("--ctx-size", "0"))

odd = {}
if MODEL:
    with open(MODEL + ".starts", "a") as f:
        f.write(" ".join(args) + "\n")
    if os.path.exists(MODEL + ".fake"):
        with open(MODEL + ".fake") as f:
            odd = json.load(f)
if CONTEXT > odd.get("memory", CONTEXT):
    print("alloc_tensor_range: failed to allocate CPU buffer of size 34359738368", file=sys.stderr)
    print("\n".join("llama_init: giving up, line %d" % i for i in range(60)), file=sys.stderr)
    sys.exit(1)
if CONTEXT > odd.get("killed", CONTEXT):
    os.kill(os.getpid(), signal.SIGKILL)
if "dies" in odd:
    print(odd["dies"], file=sys.stderr)
    sys.exit(1)
time.sleep(odd.get("loads", 0))
if "maps" in odd:
    with open(MODEL + ".maps", "w+b") as f:
        f.truncate(odd["maps"] << 20)
        weights = mmap.mmap(f.fileno(), 0, access=mmap.ACCESS_READ)
    for at in range(0, len(weights), 4096):
        weights[at]
if "--mute" in args:
    mute = socket.create_server(("127.0.0.1", PORT))
    time.sleep(600)
if odd.get("crashes"):
    with open(MODEL + ".starts") as f:
        odd["crashes"] = len(f.readlines()) == 1


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def send(self, code, body, ctype="application/json"):
        data = body.encode()
        self.send_response(code)
        self.send_header("content-type", ctype)
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def authorized(self):
        return not KEY or self.headers.get("authorization") == "Bearer " + KEY

    def do_GET(self):
        if self.path == "/health":
            return self.send(200, '{"status":"ok"}')
        if not self.authorized():
            return self.send(401, '{"error":"bad key"}')
        if self.path == "/v1/models":
            meta = {"n_ctx": CONTEXT} if CONTEXT else None
            return self.send(200, json.dumps({"data": [{"id": ALIAS, "meta": meta}]}))
        self.send(404, "{}")

    def do_POST(self):
        if not self.authorized():
            return self.send(401, '{"error":"bad key"}')
        if odd.get("crashes"):
            os._exit(1)
        size = int(self.headers.get("content-length", 0))
        body = json.loads(self.rfile.read(size))
        if self.path.endswith("/input_tokens"):
            return self.send(200, json.dumps({"input_tokens": size, "of": body.get("model")}))
        if size > odd.get("limit", size):
            return self.send(400, json.dumps({"error": {
                "code": 400, "type": "exceed_context_size_error", "n_prompt_tokens": size, "n_ctx": CONTEXT,
                "message": "request (%d tokens) exceeds the available context size (%d tokens), try increasing it" % (size, CONTEXT),
            }}, indent=1))
        time.sleep(odd.get("reads", 0))
        said = "served %s as %s with %s" % (body.get("model"), ALIAS, " ".join(args))
        if self.path == "/v1/embeddings":
            return self.send(200, json.dumps({"data": [{"embedding": [0.5, 0.5]}], "model": ALIAS}))
        if body.get("stream"):
            chunks = [
                {"choices": [{"index": 0, "delta": {"content": said}, "finish_reason": None}]},
                {"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]},
            ]
            data = "".join("data: %s\n\n" % json.dumps(c) for c in chunks) + "data: [DONE]\n\n"
            return self.send(200, data, "text/event-stream")
        self.send(200, json.dumps({"choices": [{"index": 0, "message": {"role": "assistant", "content": said}, "finish_reason": "stop"}]}))


class Server(ThreadingHTTPServer):
    def server_bind(self):
        # Python's own asks for the name of the address, for which a Mac can
        # need half a minute.
        socketserver.TCPServer.server_bind(self)
        self.server_name, self.server_port = "localhost", PORT


Server(("127.0.0.1", PORT), H).serve_forever()
