# SPDX-License-Identifier: GPL-3.0-or-later
"""An MCP server with the one tool that `--permission-prompt-tool` names. It
writes down what it is asked and answers as `ASK_ANSWER` says (a JSON object, with
`"$input"` for the tool's own input), after `ASK_DELAY` seconds. Nothing is
printed besides the protocol."""

import json
import os
import sys
import time

LOG, ANSWER, DELAY = os.environ["ASK_LOG"], os.environ["ASK_ANSWER"], float(os.environ.get("ASK_DELAY", "0"))


def log(what, value):
    with open(LOG, "a", encoding="utf-8") as f:
        f.write(json.dumps({"at": round(time.time(), 1), what: value}) + "\n")


for line in sys.stdin:
    try:
        ask = json.loads(line)
    except ValueError:
        continue
    method, params = ask.get("method"), ask.get("params") or {}
    if "id" not in ask:
        log("notification", ask)
        continue
    if method == "initialize":
        result = {"protocolVersion": params.get("protocolVersion"), "capabilities": {"tools": {}},
                  "serverInfo": {"name": "trial", "version": "1"}}
    elif method == "tools/list":
        result = {"tools": [{"name": "ask", "description": "Asks the user",
                             "inputSchema": {"type": "object", "additionalProperties": True}}]}
    elif method == "tools/call":
        log("asked", params)
        time.sleep(DELAY)
        given = (params.get("arguments") or {}).get("input")
        answer = {k: given if v == "$input" else v for k, v in json.loads(ANSWER).items()}
        result = {"content": [{"type": "text", "text": json.dumps(answer)}]}
        log("answered", answer)
    else:
        result = {}
    print(json.dumps({"jsonrpc": "2.0", "id": ask["id"], "result": result}), flush=True)
