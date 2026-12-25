# SPDX-License-Identifier: GPL-3.0-or-later
"""Succeeds when a request a CLI sent to the stand-in model server (see
refusing-model.py) lists TermOS's skills (D-098): their names, and the
start of the `termos` skill's description, as the CLI passes them to the
model.

Usage: skills-listed.py REQUESTS.jsonl PATH-PREFIX [names]

The prefix has no leading slash (`v1/messages`): Git Bash on Windows
would turn `/v1/...` into a Windows path.

With `names`, only the names and their files: Codex leaves the
descriptions out since 0.176 (D-132). What the skills are for is in the
instructions of TermOS's MCP server, so those must be there instead.
"""

import json
import sys

log, prefix = sys.argv[1], sys.argv[2].lstrip("/")
NAMES = ["termos", "termos-dev", "termos-agents"]
names_only = sys.argv[3:] == ["names"]


def missing(body):
    """What a request lacks. Paths may have Windows' separators, escaped
    once more for each level of JSON."""
    flat = body.replace("\\", "/")
    while "//" in flat:
        flat = flat.replace("//", "/")
    out = [n for n in NAMES if n not in flat]
    if names_only:
        if "termos-dev" in flat and "SKILL.md" not in flat:
            out.append("where the skills are (SKILL.md)")
        want = "Read `termos-dev` to install a language"
    else:
        want = "Use the TermOS terminal desktop you are running in"
    if want not in body:
        out.append(repr(want))
    return out


try:
    with open(log, encoding="utf-8") as f:
        requests = [json.loads(line) for line in f if line.strip()]
except FileNotFoundError:
    requests = []
to_model = [r for r in requests if r["path"].lstrip("/").startswith(prefix)]
print(f"{len(requests)} requests reached the stand-in, {len(to_model)} to {prefix}")
for r in to_model:
    if not missing(r["body"]):
        at = r["body"].find("termos-agents")
        print("TermOS's skills are listed:", r["body"][max(0, at - 200):at + 200])
        sys.exit(0)
print("no request listed TermOS's skills; paths:", [r["path"] for r in requests])
for r in to_model[:2]:
    body = r["body"]
    print("a request without:", missing(body))
    # The parts about TermOS or skills, not its first page.
    at = 0
    for _ in range(6):
        found = [i for i in (body.find(w, at) for w in ("termos", "TermOS", "kills")) if i >= 0]
        if not found:
            break
        at = min(found)
        print("  …", body[max(0, at - 150):at + 450].replace("\n", " "))
        at += 450
sys.exit(1)
