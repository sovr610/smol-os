# SPDX-License-Identifier: GPL-3.0-or-later
"""Starts Codex's window on a terminal, as in a TermOS pane, and succeeds
when it draws itself (D-132).

`codex exec` does not show whether the window starts: only the window uses
Codex's shared background server, which needs OpenAI's whole package, and
which TermOS's shim leaves out. Codex must have a model provider other
than `openai` in its settings: a Codex that is signed out starts without
the server, and would pass with the fault there.

Usage: codex-window.py CODEX (Unix only; TermOS's shim)
"""

import fcntl
import os
import pty
import re
import select
import signal
import struct
import sys
import termios
import time

codex = sys.argv[1]
pid, fd = pty.fork()
if pid == 0:
    # A pane's environment, without a server behind it: hooks find none
    # and do nothing.
    os.environ.update(TERM="xterm-256color", TERMOS="/nonexistent/socket,1,$0", TERMOS_PANE="1")
    os.execv(codex, [codex])

fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 40, 120, 0, 0))
seen = b""
end = time.monotonic() + 60
status = None
while time.monotonic() < end:
    ready, _, _ = select.select([fd], [], [], 0.5)
    if ready:
        try:
            data = os.read(fd, 65536)
        except OSError:
            data = b""
        if not data:
            break
        seen += data
        # What a terminal answers: where the cursor is, what it is, its
        # colours. Codex waits for some of these.
        if b"\x1b[6n" in data:
            os.write(fd, b"\x1b[1;1R")
        if b"\x1b[c" in data or b"\x1b[0c" in data:
            os.write(fd, b"\x1b[?62;22c")
        for n in (b"10", b"11"):
            if b"\x1b]" + n + b";?" in data:
                os.write(fd, b"\x1b]" + n + b";rgb:0000/0000/0000\x1b\\")
    text = re.sub(rb"\x1b(\[[0-9;?<=>]*[ -/]*[@-~]|\][^\x07\x1b]*(\x07|\x1b\\)|.)", b" ", seen)
    text = text.decode("utf-8", "replace")
    # Its first screen, or its question about the folder or the hooks.
    if re.search(r"OpenAI\s+Codex|[Tt]rust\s+the|hooks?\s+need", text):
        print("Codex's window started:", " ".join(text.split())[:400])
        status = 0
        break
else:
    text = "(nothing in 60 seconds) " + seen.decode("utf-8", "replace")
if status is None:
    print("Codex's window did not start:")
    print(" ".join(text.split())[:3000])
    status = 1
try:
    os.kill(pid, signal.SIGKILL)
except ProcessLookupError:
    pass
sys.exit(status)
