# SPDX-License-Identifier: GPL-3.0-or-later
"""Step 4 of the trial (`.github/workflows/trial-codex-local.yml`): the same
small coding tasks for Codex CLI, through the translation (`proxy.py`), and for
TermOS's own agent, through TermOS's router. Both on the same model, run by the
same llama-server with the same context, on the same machine, in the same
folder, one after the other.

Whether a task is solved says its test, run outside the agent on a copy with
the test as it was. Each agent first gets a question that does not count: the
model reads its long instructions once and then has them ready, as it would for
who works with it for a while. How long that takes is a result, too.

Usage: compare.py MODEL REPETITION PART PARTS
MODEL as for `termos model pull`; PART of PARTS (from 1) are the tasks this job
does. $TRIAL_MINUTES is the limit for a task, $TRIAL_JOB_MINUTES that of all of
them together.
"""

import os
import re
import shutil
import sys
import time

import proxy
import trial
from trial import OUT, REPO, result, say

MINUTES = int(os.environ.get("TRIAL_MINUTES") or 9)
UNTIL = time.monotonic() + 60 * int(os.environ.get("TRIAL_JOB_MINUTES") or 100)


def machine():
    with open("/proc/cpuinfo", encoding="utf-8") as f:
        cpu = next((line.split(":", 1)[1].strip() for line in f if line.startswith("model name")), "?")
    with open("/proc/meminfo", encoding="utf-8") as f:
        memory = {line.split(":")[0]: int(line.split()[1]) // 1024 for line in f}
    return f"{os.cpu_count()} × {cpu}, {memory['MemTotal']} MiB", memory["MemAvailable"]


def main(wanted, repetition, part, parts):
    # The fixes are for `check.py`. No agent may find them.
    shutil.rmtree(trial.HERE / "fixes", ignore_errors=True)
    trial.config()
    base = trial.base_prompt()
    status, text = trial.termos("model", "pull", wanted, "--yes")
    if status != 0:
        trial.broken(f"cannot download {wanted}: {trial.short(text, 1000)}")
    router = trial.Router()
    model = router.id_of(wanted)
    trial.config(model, MINUTES)
    trial.catalog([model], base)
    say(trial.termos("harness", "status")[1])
    say(trial.termos("sandbox", "status")[1])
    server = router.load(model)
    about, free = machine()
    result("machine", model, "info", f"{about}; {free} MiB free with the model loaded",
           repetition=repetition, part=part)
    say(f"llama-server, started by TermOS: {' '.join(server[2]).strip()}")
    name = re.sub(r"[^A-Za-z0-9.]+", "-", model)
    p = proxy.Proxy(0, server[0], server[1], OUT / "logs" / f"proxy-{name}.jsonl").begin()

    def ask(agent, prompt, limit, log):
        """One run, with what llama-server counted meanwhile."""
        now = router.server(model)
        if now is None or now[:2] != (p.upstream, p.key):
            say("llama-server is another one now: loading the model again")
            now = router.load(model)
            p.upstream, p.key = now[:2]
        trial.settled(now)
        before, asked = trial.counts(now), len(p.entries)
        if agent == "codex":
            ran = trial.codex(prompt, p.url, model, limit, log, options=trial.LEAN)
        else:
            # The harness has the same limit, in minutes, and ends by itself.
            ran = trial.own_agent(prompt, limit + 20, log)
        ran.update(trial.used(before, trial.counts(now)))
        ran["requests"] = len(p.entries) - asked
        ran["refused"] = [e["error"] for e in p.entries[asked:] if e.get("error")]
        return ran

    mine = trial.tasks()[part - 1::parts]
    # Who begins changes, in case the machine gets slower or faster.
    agents = ["codex", "termos"] if (repetition + part) % 2 else ["termos", "codex"]
    for agent in agents:
        say(f"\n--- {agent}: a first question, which does not count")
        trial.fresh(REPO)
        ran = ask(agent, "Answer with the word ready. Use no tool and change no file.",
                  60 * MINUTES * 2 if agent == "codex" else 60 * MINUTES, f"warm-{agent}")
        result("first question", f"{model}, {agent}", "works" if ran["completed"] else "fails",
               trial.why(ran), model=model, agent=agent, repetition=repetition,
               seconds=ran["seconds"], read=ran.get("read"), said=ran.get("said"),
               read_seconds=ran.get("read_seconds"), said_seconds=ran.get("said_seconds"))
        for task in mine:
            log = f"{task}-{agent}-{repetition}"
            more = {"model": model, "agent": agent, "task": task, "repetition": repetition}
            if time.monotonic() + 60 * (MINUTES + 1) > UNTIL:
                result("compare", log, "skipped", "no time left in this job", **more)
                continue
            say(f"\n--- {task}, {agent}, run {repetition}")
            trial.lay_out(task)
            ran = ask(agent, trial.prompt_of(task), 60 * MINUTES, log)
            solved, seen = trial.judge(task)
            (OUT / "logs" / f"{log}.diff").write_text(trial.git_diff(), encoding="utf-8")
            result("compare", log, "works" if solved else "fails", seen, **more,
                   seconds=ran["seconds"], late=ran["late"], completed=ran["completed"],
                   commands=ran["commands"], read=ran.get("read"), said=ran.get("said"),
                   read_seconds=ran.get("read_seconds"), said_seconds=ran.get("said_seconds"),
                   usage=ran.get("usage"), requests=ran["requests"], refused=ran["refused"],
                   problems=[trial.short(w, 500) for w in dict.fromkeys(ran["problems"])])


if __name__ == "__main__":
    (OUT / "logs").mkdir(parents=True, exist_ok=True)
    main(sys.argv[1], *(int(a) for a in sys.argv[2:5]))
