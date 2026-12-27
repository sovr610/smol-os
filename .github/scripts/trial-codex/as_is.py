# SPDX-License-Identifier: GPL-3.0-or-later
"""Step 2 of the trial (`.github/workflows/trial-codex-local.yml`): the real
Codex with what there is today, without a translation: against TermOS's model
router, against the llama-server that TermOS installs, with small real models,
and against a stand-in that is silent for a while. Shows what breaks, with the
errors as Codex shows them.

Usage: as_is.py MODEL... (as for `termos model pull`; they are downloaded)
"""

import os
import re
import sys
import threading
from pathlib import Path

import standin
import trial
from trial import OUT, ROOT, result, say, short

# Codex tries again up to five times. Once is enough to see an error.
ONCE = ["model_providers.termos-local.request_max_retries=0",
        "model_providers.termos-local.stream_max_retries=0"]

SILENT = int(os.environ.get("TRIAL_SILENT") or 330)


def told(step, case, ran, right=None, **more):
    """A result: `right` says whether it did what it should, else a completed
    turn is enough."""
    works = ran["completed"] and (right is None or right)
    result(step, case, "works" if works else "fails", trial.why(ran), seconds=ran["seconds"],
           problems=[short(p, 1000) for p in dict.fromkeys(ran["problems"])], **more)


def silence():
    """A model that says nothing for more than 300 s, in both ways a server can
    be silent. The stand-in takes everything else."""
    def one(script, case):
        backend = standin.serve(lenient=True)
        threading.Thread(target=backend.serve_forever, daemon=True).start()
        ran = trial.codex("Say hello.", f"http://127.0.0.1:{backend.server_address[1]}",
                          f"trial/{script}", SILENT + 120, f"as-is-{script}", options=ONCE,
                          cwd=ROOT / "work" / script)
        told("as is", case, ran)

    threads = [threading.Thread(target=one, args=a) for a in (
        ("silent", f"{SILENT} s without an answer (as llama-server)"),
        ("comments", f"{SILENT} s of comments only (as TermOS's router)"))]
    for t in threads:
        t.start()
    return threads


def dropped():
    """How often llama-server said that it left a tool out."""
    count = 0
    for log in Path(os.environ["XDG_STATE_HOME"]).rglob("models.log*"):
        count += len(re.findall(r"unsupported Responses tool type",
                                log.read_text(encoding="utf-8", errors="replace")))
    return count


def main(wanted):
    trial.config()
    base = trial.base_prompt()
    for model in wanted:
        status, text = trial.termos("model", "pull", model, "--yes")
        if status != 0:
            trial.broken(f"cannot download {model}: {short(text, 1000)}")
    trial.desktop()
    router = trial.Router()
    ids = [router.id_of(m) for m in wanted]
    trial.catalog([*ids, "trial/silent", "trial/comments"], base)
    trial.fresh(trial.REPO)
    waiting = silence()

    say("\n--- TermOS's router")
    ran = trial.codex("Say hello.", router.url, ids[0], 300, "as-is-router", key=router.token,
                      options=ONCE)
    told("as is", "TermOS's router", ran)

    for model in ids:
        say(f"\n--- llama-server with {model}")
        url, key, args = router.load(model)
        say(f"started by TermOS: {' '.join(args).strip()}")
        name = re.sub(r"[^A-Za-z0-9.]+", "-", model)

        def ask(case, prompt, **how):
            return trial.codex(prompt, url, model, 600, f"as-is-{name}-{case}", key=key,
                               options=ONCE, **how)

        ran = ask("hello", "Say hello. Use no tool.")
        told("as is", f"{model}: a first turn", ran, model=model)
        if ran["thread"] and ran["completed"]:
            told("as is", f"{model}: a second turn", ask("second", "Say it again.",
                 resume=ran["thread"]), model=model)
        before = dropped()
        ran = ask("mcp", "Call the tool list_panes of the MCP server termos.")
        told("as is", f"{model}: a tool of TermOS's MCP server", ran,
             right=any(c["status"] == "completed" for c in ran["mcp"]), model=model,
             left_out=dropped() - before)
        say(f"llama-server left out {dropped() - before} tools of these requests without telling Codex")
        ran = ask("long", "Say hello.\n" + "one two three four five six seven eight\n" *
                  (trial.CONTEXT // 5))
        told("as is", f"{model}: a prompt longer than the context", ran, model=model)
    say("\n--- waiting for the two runs with a silent model")
    for t in waiting:
        t.join()


if __name__ == "__main__":
    (OUT / "logs").mkdir(parents=True, exist_ok=True)
    main(sys.argv[1:])
