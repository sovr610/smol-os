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
model = Model([("run", f"{python} wait.py 5"), ("run", f"{python} wait.py 0", outside), ("say", "All done.")])
work = os.path.abspath(work)
shutil.rmtree(work, ignore_errors=True)
os.makedirs(work)
env = {k: v for k, v in os.environ.items() if not k.startswith(("CLAUDE", "ANTHROPIC", "CODEX", "OPENAI"))}
env.update(REAL_CLI=who, REAL_PATH=os.path.abspath(path), REAL_HELPER=os.path.abspath(termos), REAL_WORK=work,
           REAL_PORT=str(model.port), REAL_PYTHON=python, DISABLE_AUTOUPDATER="1")
done = subprocess.run(["cargo", "test", "--locked", "-p", "termos-harness", "--no-default-features", "--test", "real", "--",
                       "--ignored", "--nocapture"], env=env, check=False)
at = model.saw("STEER to the left")
print(f"{who}: the model saw the message in request {at} of {sum(1 for _, t, _ in model.requests() if t is not None)}")
if done.returncode or at != 2:
    print(f"::error title={who} in a plan::it does not listen or ask as TermOS needs it (docs: .github/scripts/trial-live)")
    sys.exit(1)
