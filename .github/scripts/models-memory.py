#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Compares TermOS's estimate of a loaded model's memory with what llama.cpp
says it took (the `models` job of CI).

usage: models-memory.py REPO MODELS_JSON ROUTER_LOG
"""
import json
import re
import sys

repo, models, log = sys.argv[1:]
MIB = 1 << 20

entry = next(m for m in json.load(open(models))["data"] if m["termos"]["repo"] == repo)
estimate = {k: v / MIB for k, v in entry["termos"]["estimate"].items() if k != "known"}
if not (entry["termos"]["loaded"] and entry["termos"]["estimate"]["known"]):
    sys.exit(f"{repo} is not loaded, or its architecture not known: {entry}")

# `… CPU KV buffer size =  1024.00 MiB`, and so for the others. The runner has
# no GPU, so all of it is system memory. Of the weights the largest counts: a
# CPU build may copy them into another order, and the file they came from can
# then leave memory.
took = {"model": 0.0, "KV": 0.0, "RS": 0.0, "compute": 0.0}
for line in open(log, errors="replace"):
    m = re.search(r"\b(model|KV|RS|compute) buffer size = +([0-9.]+) MiB", line)
    if m and m[1] == "model":
        took["model"] = max(took["model"], float(m[2]))
    elif m:
        took[m[1]] += float(m[2])
if not took["KV"]:
    sys.exit("llama.cpp's log says nothing of its memory: did its words change?")

pairs = [
    # What it is, TermOS's number, llama.cpp's, and how far apart they may be:
    # the caches are counted exactly, the buffers are not.
    ("caches", estimate["kv_cache"], took["KV"] + took["RS"], 0.98, 1.05),
    ("all", estimate["weights"] + estimate["kv_cache"] + estimate["overhead"], sum(took.values()), 0.95, 2.0),
]
print(f"{repo}: {entry['context_length']} tokens of context; llama.cpp: {took}")
bad = False
for what, ours, theirs, least, most in pairs:
    factor = ours / theirs
    ok = least <= factor <= most
    bad |= not ok
    print(f"  {what}: estimated {ours:.0f} MiB, took {theirs:.0f} MiB, factor {factor:.2f}{'' if ok else '  <- too far'}")
sys.exit(bad)
