# SPDX-License-Identifier: GPL-3.0-or-later
"""Checks the trial's tasks before anything costs an hour
(`.github/workflows/trial-codex-local.yml`), without Codex and without a model:
each task's test fails as the agents get it, and passes with the fix in `fixes/`
(which the agents never see: the jobs with agents delete it).

Usage: check.py
"""

import os
import subprocess
import sys

os.environ.setdefault("TRIAL_DIR", os.path.join(os.environ.get("RUNNER_TEMP") or "/tmp", "trial-check"))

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


if __name__ == "__main__":
    check_tasks()
    if FAILED:
        print(f"::error::the trial's own parts are broken: {', '.join(FAILED)}")
        sys.exit(1)
    print("The trial's own parts are in order.")
