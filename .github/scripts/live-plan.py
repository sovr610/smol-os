# SPDX-License-Identifier: GPL-3.0-or-later
"""A plan of the harness with the real Claude Code or Codex, which is told
something while it works, and asks (M12e, D-176; `tests/real.rs` of termos-harness).
The model is a stand-in here, so what the CLI really sent on is seen.

Usage: live-plan.py claude|codex PATH-OF-IT TERMOS WORK
"""

import os
import shutil
import subprocess
import sys

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "trial-live"))
from model import Model  # noqa: E402

who, path, termos, work = sys.argv[1:]
python = "python" if os.name == "nt" else "python3"
# Codex asks when the model wants a command outside of its sandbox.
outside = {} if who == "claude" else {"sandbox_permissions": "require_escalated", "justification": "It needs the network."}
work = os.path.abspath(work)
bad = False


def plan(test, model):
    """Runs one test of `real.rs` against this model, in a folder of its own: a CLI
    can still hold a file of the last one on Windows."""
    at = os.path.join(work, test)
    shutil.rmtree(at, ignore_errors=True)
    os.makedirs(at)
    env = {k: v for k, v in os.environ.items() if not k.startswith(("CLAUDE", "ANTHROPIC", "CODEX", "OPENAI"))}
    env.update(REAL_CLI=who, REAL_PATH=os.path.abspath(path), REAL_HELPER=os.path.abspath(termos), REAL_WORK=at,
               REAL_PORT=str(model.port), REAL_PYTHON=python, DISABLE_AUTOUPDATER="1")
    return subprocess.run(["cargo", "test", "--locked", "-p", "termos-harness", "--no-default-features", "--test", "real", "--",
                           "--exact", test, "--ignored", "--nocapture"], env=env, check=False).returncode


def asked(model):
    return sum(1 for _, tools, _ in model.requests() if tools is not None)


model = Model([("run", f"{python} wait.py 5"), ("run", f"{python} wait.py 0", outside), ("say", "All done.")])
code = plan("a_real_one_listens_and_asks", model)
at = model.saw("STEER to the left")
print(f"{who}: the model saw the message in request {at} of {asked(model)}")
if code or at != 2:
    print(f"::error title={who} in a plan::it does not listen or ask as TermOS needs it (docs: .github/scripts/trial-live)")
    bad = True

# In the middle of its work the plan's limit is reached, which resets soon (D-180).
model = Model([("run", f"{python} wait.py 1"), ("limit", 20), ("say", "All done.")])
code = plan("a_real_one_goes_on_after_its_limit", model)
at = model.saw("You were stopped in the middle of this task")
print(f"{who}: the model was told to go on in request {at} of {asked(model)}")
if code or at is None:
    print(f"::error title={who} at its limit::it does not say when that resets, or does not go on in its conversation")
    bad = True
sys.exit(bad)
