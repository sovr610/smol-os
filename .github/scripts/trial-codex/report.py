# SPDX-License-Identifier: GPL-3.0-or-later
"""The last job of the trial (`.github/workflows/trial-codex-local.yml`): all
results as one page of Markdown, for the summary of the run.

Usage: report.py FOLDER ALL.jsonl > PAGE.md
FOLDER has the artifacts of the other jobs, each with a `results.jsonl`; all of
their lines go to ALL.jsonl.
"""

import json
import math
import statistics
import sys
from collections import defaultdict
from pathlib import Path

NAMES = {"codex": "Codex", "termos": "TermOS's agent"}


def cell(value, most=400):
    text = " ".join(str(value if value is not None else "").split())
    text = text if len(text) <= most else text[:most] + "…"
    for a, b in (("&", "&amp;"), ("<", "&lt;"), ("|", "\\|"), ("`", "'")):
        text = text.replace(a, b)
    return text


def table(heads, rows):
    if not rows:
        print("No results.\n")
        return
    print("| " + " | ".join(heads) + " |")
    print("| " + " | ".join("---" for _ in heads) + " |")
    for row in rows:
        print("| " + " | ".join(cell(c) for c in row) + " |")
    print()


def middle(values, unit=""):
    values = [v for v in values if v is not None]
    return f"{statistics.median(values):.0f}{unit}" if values else "?"


def speed(rows, tokens, seconds):
    """Tokens in a second, over all of `rows`."""
    all_seconds = sum(r.get(seconds) or 0 for r in rows)
    return f"{sum(r.get(tokens) or 0 for r in rows) / all_seconds:.1f}" if all_seconds else "?"


def compare(rows):
    for model in sorted({r["model"] for r in rows}):
        here = [r for r in rows if r["model"] == model]
        print(f"### {cell(model)}\n")
        table(["", "solved", "out of time", "ended with an error", "skipped", "median time",
               "median time when solved", "tokens read / written (median)",
               "tokens a second, read / written"], [[
                   NAMES[agent],
                   f"{sum(r['outcome'] == 'works' for r in done)} of {len(done)}",
                   sum(bool(r["late"]) for r in done),
                   sum(not r["completed"] and not r["late"] for r in done),
                   sum(r["outcome"] == "skipped" for r in here if r["agent"] == agent),
                   middle([r["seconds"] for r in done], " s"),
                   middle([r["seconds"] for r in done if r["outcome"] == "works"], " s"),
                   f"{middle([r.get('read') for r in done])} / {middle([r.get('said') for r in done])}",
                   f"{speed(done, 'read', 'read_seconds')} / {speed(done, 'said', 'said_seconds')}",
               ] for agent in NAMES for done in [[
                   r for r in here if r["agent"] == agent and r["outcome"] != "skipped"]]])
        n = min(sum(r["agent"] == a and r["outcome"] != "skipped" for r in here) for a in NAMES)
        print(f"With {n} runs for each agent, a difference of fewer than {math.ceil(math.sqrt(2 * n))} "
              "solved runs can well be chance.\n")
        print("Each task, solved runs and the time of each run (✓ solved, ✗ not, … out of time):\n")
        runs = defaultdict(list)
        for r in sorted(here, key=lambda r: r["repetition"]):
            mark = {"works": "✓", "skipped": "skipped"}.get(r["outcome"], "…" if r.get("late") else "✗")
            seconds = f" {r['seconds']:.0f} s" if r.get("seconds") else ""
            runs[r["task"], r["agent"]].append(mark + seconds)
        table(["task", *NAMES.values()], [
            [task, *(", ".join(runs[task, agent]) for agent in NAMES)]
            for task in sorted({r["task"] for r in here})])
        errors = defaultdict(int)
        for r in here:
            for p in r.get("problems") or []:
                errors[NAMES[r["agent"]], p] += 1
            for e in r.get("refused") or []:
                errors["the model server, to Codex", f"{e.get('code')}: {e.get('message')}"] += 1
        if errors:
            print("What the agents reported as errors:\n")
            table(["who", "times", "what"], [[w, n, p] for (w, p), n in sorted(
                errors.items(), key=lambda e: -e[1])][:15])


def main(folder, everything):
    rows = []
    for file in sorted(Path(folder).rglob("results.jsonl")):
        rows += [json.loads(line) for line in file.read_text(encoding="utf-8").splitlines()]
    Path(everything).write_text("".join(json.dumps(r) + "\n" for r in rows), encoding="utf-8")
    steps = defaultdict(list)
    for r in rows:
        steps[r["step"]].append(r)

    print("# Trial: Codex CLI on a local model\n")
    print("What each part is and how it was measured: `.github/workflows/trial-codex-local.yml`. "
          "The logs, the requests and the changes of each run are in the artifacts.\n")
    print("## 1. What Codex sends\n")
    table(["", ""], [[r["case"], r["detail"]] for r in steps.pop("record", [])])
    print("## 2. As it is\n")
    table(["Codex against", "", "time", "what it said"], [
        [r["case"], r["outcome"], f"{r.get('seconds')} s", r["detail"]]
        for r in steps.pop("as is", [])])
    print("## 3. With a translation\n")
    print("First a stand-in in the model's place, which calls the tools for sure; then the models.\n")
    table(["model", "", "", "time", "what it said"], [
        [step.partition(", ")[2] or "stand-in", r["case"], r["outcome"], f"{r.get('seconds')} s",
         r["detail"]] for step in [s for s in steps if s.startswith("translated")]
        for r in steps[step]])
    print("## 4. Coding tasks\n")
    if steps["compare"]:
        compare(steps["compare"])
    else:
        print("No results.\n")
    print("The first question of each job, before anything of it is in the model's memory:\n")
    table(["model", "agent", "", "median time", "median tokens read"], [
        [model, NAMES[agent], f"{sum(r['outcome'] == 'works' for r in some)} of {len(some)} answered",
         middle([r["seconds"] for r in some], " s"), middle([r.get("read") for r in some])]
        for model in sorted({r["model"] for r in steps["first question"]}) for agent in NAMES
        for some in [[r for r in steps["first question"]
                      if r["model"] == model and r["agent"] == agent]] if some])
    print("Machines: " + "; ".join(sorted({cell(r["detail"].split(";")[0])
                                           for r in steps["machine"]})) + "\n")


if __name__ == "__main__":
    main(*sys.argv[1:3])
