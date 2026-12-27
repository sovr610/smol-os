# SPDX-License-Identifier: GPL-3.0-or-later
"""Step 3 of the trial (`.github/workflows/trial-codex-local.yml`): the real
Codex with a translation (`proxy.py`) between it and the model. Does a turn
with a command work, a second turn, a tool of TermOS's MCP server, a prompt
longer than the context, a wait of more than 300 s?

With `scripted`, a stand-in takes the model's place: it calls the tools for
sure, and refuses what llama-server refuses. Any other arguments are models,
as for `termos model pull`: they are downloaded, and TermOS's llama-server runs
them.

Usage: translated.py scripted | MODEL...
"""

import os
import re
import sys
import threading

import proxy
import standin
import trial
from as_is import SILENT, told
from trial import OUT, REPO, result, say

LONG = "one two three four five six seven eight\n" * (trial.CONTEXT // 5)


def cases(step, p, model_for, limit):
    """The same cases for the stand-in and for a model. `model_for`: the model
    to ask for in each case."""
    def ask(case, prompt, **how):
        before = len(p.entries)
        ran = trial.codex(prompt, p.url, model_for(case), limit, f"{step}-{case}".replace(" ", "-")
                          .replace("/", "-"), options=trial.LEAN, **how)
        for e in p.entries[before:]:
            say(f"   request {e.get('n')}: {e['bytes']} bytes, {e.get('tools')} tools, "
                f"{e.get('seconds')} s, first event after {e.get('first_event')} s, calls "
                f"{e.get('calls')}, {e.get('signs_of_life')} signs of life, "
                f"error {e.get('error')}, usage {e.get('usage')}")
            for change in dict.fromkeys(e.get("changes") or []):
                say(f"      {change}")
        return ran

    trial.fresh(REPO)
    ran = ask("shell", "Run the command `echo trial-$((40 + 2)) > made.txt` in this folder. Then "
              "read made.txt and tell me what is in it.")
    made = REPO / "made.txt"
    right = made.is_file() and "trial-42" in made.read_text(encoding="utf-8", errors="replace")
    told(step, "a turn with a command", ran, right and ran["commands"] > 0, commands=ran["commands"])
    if ran["thread"]:
        ran = ask("shell", "What was in the file made.txt? Answer with that word.",
                  resume=ran["thread"])
        told(step, "a second turn", ran, "trial-42" in ran["answer"])
    else:
        result(step, "a second turn", "fails", "there is no first one")

    ran = ask("mcp", "Call the tool list_panes of the MCP server termos, and tell me the name of "
              "the session it shows.")
    called = any(c["tool"] == "list_panes" and c["status"] == "completed" for c in ran["mcp"])
    told(step, "a tool of TermOS's MCP server", ran, called and trial.SESSION in ran["answer"],
         called=called, audited=trial.audited("list_panes"))

    ran = ask("long", "Say hello.\n" + LONG)
    named = any("context window" in w for w in ran["problems"])
    # It should not work: right is Codex's own message for it.
    result(step, "a prompt longer than the context", "works" if named else "fails",
           trial.why(ran), seconds=ran["seconds"])


def scripted():
    trial.catalog([f"trial/{s}" for s in ("answer", "shell", "mcp", "silent")], trial.base_prompt())
    os.environ["TRIAL_SILENT"] = str(SILENT)
    backend = standin.serve(context=trial.CONTEXT)
    threading.Thread(target=backend.serve_forever, daemon=True).start()
    url = f"http://127.0.0.1:{backend.server_address[1]}"
    p = proxy.Proxy(0, url, log=OUT / "logs" / "proxy.jsonl").begin()

    def slow():
        ran = trial.codex("Say hello.", p.url, "trial/silent", SILENT + 120, "translated-silent",
                          cwd=trial.ROOT / "work" / "silent")
        told("translated", f"{SILENT} s without an answer", ran)

    waiting = threading.Thread(target=slow)
    waiting.start()
    cases("translated", p, lambda case: {"long": "trial/answer"}.get(case, f"trial/{case}"), 180)
    say("\n--- waiting for the run with a silent model")
    waiting.join()


def real(wanted):
    trial.config()
    base = trial.base_prompt()
    for model in wanted:
        status, text = trial.termos("model", "pull", model, "--yes")
        if status != 0:
            trial.broken(f"cannot download {model}: {trial.short(text, 1000)}")
    router = trial.Router()
    ids = [router.id_of(m) for m in wanted]
    trial.catalog(ids, base)
    for model in ids:
        say(f"\n--- through the proxy: {model}")
        url, key, _ = router.load(model)
        name = re.sub(r"[^A-Za-z0-9.]+", "-", model)
        p = proxy.Proxy(0, url, key, OUT / "logs" / f"proxy-{name}.jsonl").begin()
        cases(f"translated, {model}", p, lambda case: model, 1500)
        p.shutdown()


if __name__ == "__main__":
    (OUT / "logs").mkdir(parents=True, exist_ok=True)
    trial.config()
    trial.desktop()
    if sys.argv[1:] == ["scripted"]:
        scripted()
    else:
        real(sys.argv[1:])
