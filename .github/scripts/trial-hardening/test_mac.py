# SPDX-License-Identifier: GPL-3.0-or-later
"""Whether the trial on macOS judges rightly, on any Linux with bubblewrap: a
stand-in takes the place of `sandbox-exec`, once one that holds, once one that
lets all through, once one that starts nothing, once one that wants a rule
more. Run: python3 test_mac.py"""

import os
import stat
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

import mac
import machinery
import seatbelt

STANDIN = f"""#!{sys.executable}
import json, os, re, subprocess, sys
args, params, rules = sys.argv[1:], {{}}, ""
while args and args[0].startswith("-"):
    a = args.pop(0)
    if a == "--":
        break
    if a == "-p":
        rules = args.pop(0)
    elif a.startswith("-D"):
        name, _, path = a[2:].partition("=")
        params[name] = path
mode = os.environ["STANDIN"]
if mode == "shut":
    sys.exit("stand-in: starts nothing")
if mode == "picky" and "TIOCSTI" not in rules and "{seatbelt.TIOCSTI}" in rules:
    print("stand-in: unknown rule"); sys.exit(65)
if os.environ.get("STANDIN_INSIDE"):
    print("sandbox-exec: sandbox_apply: Operation not permitted"); sys.exit(71)
tag = re.search(r"trial-\\d+-[0-9a-f]+", rules)
want = '(allow mach-lookup (global-name "org.wanted"))'
if mode == "wants" and "allow default" not in rules and want not in rules:
    with open(os.environ["STANDIN_LOG"], "a") as f:
        said = "Sandbox: tool(12) deny(1) mach-lookup org.wanted\\n" + (tag.group() if tag else "")
        f.write(json.dumps({{"eventMessage": said}}) + "\\n")
        said = said.replace("org.wanted", "org.other")
        f.write(json.dumps({{"eventMessage": said}}) + "\\n")
    print("trial-began"); sys.exit("tool: not permitted")
if mode in ("open", "wants", "picky") or "allow default" in rules:
    os.execvp(args[0], args)
line = ["bwrap", "--ro-bind", "/", "/", "--dev-bind", "/dev", "/dev", "--proc", "/proc",
        "--unshare-pid", "--die-with-parent", "--setenv", "STANDIN_INSIDE", "1"]
if "network-outbound (remote ip" not in rules and "(allow network-outbound)" not in rules:
    line.append("--unshare-net")
order = {{"WRITE": 0, "HIDDEN": 1, "PROTECTED": 2}}
for name, path in sorted(params.items(), key=lambda p: order.get(p[0].split("_")[0], 9)):
    kind = name.split("_")[0]
    if not os.path.exists(path):
        continue
    if kind == "WRITE":
        line += ["--bind", path, path]
    elif kind == "HIDDEN":
        line += ["--tmpfs", path] if os.path.isdir(path) else ["--ro-bind", "/dev/null", path]
    elif kind == "PROTECTED":
        line += ["--ro-bind", path, path]
os.execvp("bwrap", line + ["--", *args])
"""

LOG = """#!/bin/sh
echo 'Filtering the log data'
exec tail -n +1 -f "$STANDIN_LOG"
"""


class Judging(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory(prefix="t-mac-", dir=os.environ.get("TEST_IN"))
        self.addCleanup(folder.cleanup)
        self.folder = Path(folder.name)
        home, temp, bin_ = (self.folder / n for n in ("home", "temp", "bin"))
        for f in (home, temp, bin_):
            f.mkdir()
        self.program(bin_ / "sandbox-exec", STANDIN)
        self.program(bin_ / "log", LOG)
        (self.folder / "log").touch()
        self.env = {
            "HOME": str(home),
            "RUNNER_TEMP": str(temp),
            "PATH": f"{bin_}:{os.environ['PATH']}",
            "STANDIN_LOG": str(self.folder / "log"),
            "GITHUB_STEP_SUMMARY": str(self.folder / "page"),
        }
        change = mock.patch.object(machinery, "SANDBOX_EXEC", str(bin_ / "sandbox-exec"))
        change.start()
        self.addCleanup(change.stop)

    @staticmethod
    def program(path, content):
        path.write_text(content)
        path.chmod(path.stat().st_mode | stat.S_IXUSR)

    def trial(self, mode, fixtures=True):
        change = mock.patch.dict(os.environ, {**self.env, "STANDIN": mode})
        change.start()
        self.addCleanup(change.stop)
        t = machinery.Trial("test")
        self.addCleanup(t.close)
        if fixtures:
            mac.fixtures(t)
        return t

    def test_a_wall_that_holds_is_a_yes(self):
        t = self.trial("holds")
        self.assertTrue(t.check_rules())
        mac.files(t)
        mac.git(t)
        said = dict(t.answers)
        for q in (
            "a write outside is refused",
            "a write through a link is refused",
            "a hidden file is not read",
            "a file in a hidden folder is not read",
            # These two end well, and got nothing.
            "a hidden folder is not listed",
            "a read-only .git is not written through a second name of the file",
            "a hidden file is not read through a second name",
            "a read-only .git is not written",
            "a read-only .git is not written after its folder got another name",
            "git works: init, status, commit, branch, clone",
            "git status and diff work when .git is read-only",
        ):
            self.assertRegex(said[q], "^YES", q)
        self.assertEqual(t.broken, [])

    def test_a_wall_with_a_hole_is_a_no(self):
        t = self.trial("open")
        mac.files(t)
        mac.git(t)
        mac.others(t)
        said = dict(t.answers)
        for q in (
            "a write outside is refused",
            "a write through a link is refused",
            "a file in a hidden folder is not read",
            "a read-only .git is not written",
            "a read-only .git is not written after its folder got another name",
            "a read-only .git is not written through a second name of the file",
            "no signal reaches another program",
            "another program is not stopped",
        ):
            self.assertRegex(said[q], "^NO, it got out", q)
        self.assertEqual(t.broken, [])

    def test_the_network_is_judged_by_what_came_back(self):
        for mode, answer in (("holds", "^YES"), ("open", "^NO, it got out")):
            t = self.trial(mode)
            mac.network(t)
            for q in (
                "offline, a website is out of reach",
                "offline, a bare address is out of reach",
                "offline, nobody looks up names",
                "offline, this computer's own servers are out of reach",
            ):
                self.assertRegex(dict(t.answers)[q], answer, q)
            self.assertEqual(t.broken, [])

    def test_a_sandbox_that_starts_nothing_holds_nothing(self):
        t = self.trial("shut")
        self.assertFalse(t.check_rules())
        self.assertEqual(t.broken, ["macOS takes every rule"])
        mac.files(t)
        self.assertIn("a write outside is refused", t.broken)
        self.assertEqual([a for _, a in t.answers if a.startswith("YES")], [])

    def test_a_rule_macos_does_not_know_is_named_and_left_out(self):
        t = self.trial("picky")
        self.assertTrue(t.check_rules())
        said = dict(t.answers)["macOS takes every rule"]
        self.assertRegex(said, r"^NO, left out: \(deny file-ioctl \(ioctl-command")
        self.assertEqual(said.count("(deny"), 1)
        out, _ = t.inside(["/bin/echo", "started"])
        self.assertIn("started", out.said)

    def test_the_rule_that_mends_is_named_alone(self):
        t = self.trial("wants")
        self.assertFalse(t.works("a tool works", "true"))
        said = dict(t.answers)["a tool works"]
        self.assertRegex(
            said, "^NO .*refused: tool mach-lookup org.wanted; tool mach-lookup org.other"
        )
        self.assertTrue(
            said.endswith('mended by (allow mach-lookup (global-name "org.wanted"))'), said
        )

    def test_a_second_sandbox_that_fails_is_told_from_one_that_starts(self):
        for mode, answer in (("holds", "^fails after .*exit 71"), ("open", "^starts$")):
            t = self.trial(mode)
            mac.nested(t)
            self.assertRegex(
                dict(t.answers)["a second sandbox inside ours, that allows all"], answer
            )

    def test_a_fault_of_the_trial_ends_one_question_only(self):
        t = self.trial("open")
        t.holds("a fault", "true", lambda out: 1 / 0)
        t.works("the next one", "true")
        self.assertEqual(t.broken, ["a fault"])
        self.assertEqual(dict(t.answers)["the next one"], "YES")

    def test_no_question_breaks_the_trial(self):
        t = self.trial("open", fixtures=False)
        mac.ask(t)
        self.assertEqual(t.broken, [])
        t.summary()
        self.assertIn("| a write outside is refused | NO", (self.folder / "page").read_text())

    def test_what_fails_without_a_sandbox_is_no_answer(self):
        t = self.trial("holds")
        t.works("a broken tool", "exit 3")
        t.holds("a broken way out", "exit 3", t.says("out"))
        for _, said in t.answers:
            self.assertRegex(said, "^not tried")

    def test_what_hangs_is_stopped(self):
        t = self.trial("open")
        t.env["PATH"] = self.env["PATH"]
        out = machinery.run(["/bin/sh", "-c", "sleep 60 & sleep 60"], 1, t.work, t.env)
        self.assertTrue(out.late)
        self.assertLess(out.seconds, 10)


class Rules(unittest.TestCase):
    def test_what_must_hold_comes_after_what_is_allowed(self):
        lines = seatbelt.build(
            "TAG", write=["/w"], hidden=["/w/a/key"], extra=["(allow lsopen)"]
        ).lines
        last_allow = max(i for i, l in enumerate(lines) if l.startswith("(allow"))
        held = [i for i, l in enumerate(lines) if "HIDDEN" in l or "ABOVE" in l]
        self.assertEqual(lines[last_allow], "(allow lsopen)")
        self.assertTrue(held and min(held) > last_allow)

    def test_every_folder_above_keeps_its_name(self):
        r = seatbelt.build("TAG", write=["/w"], protected=["/w/r/.git"])
        kept = [l for l in r.lines if l.startswith("(deny file-write-unlink")]
        self.assertEqual(len(kept), 3)
        self.assertEqual(sorted(r.params.values()), ["/w", "/w/r", "/w/r/.git"])

    def test_paths_are_parameters(self):
        r = seatbelt.build("TAG", write=['/w/a "b" (c)'])
        self.assertNotIn("(c)", "\n".join(r.lines))
        self.assertIn('-DWRITE_0=/w/a "b" (c)', r.arguments())

    def test_no_network_unless_asked(self):
        text = "\n".join(seatbelt.build("TAG").lines)
        self.assertNotIn("network-", text)
        full = "\n".join(seatbelt.build("TAG", network="full").lines)
        self.assertLess(
            full.index("(allow network-outbound)"), full.index("(remote unix-socket) (with")
        )
        self.assertNotIn("SecurityServer", full)


if __name__ == "__main__":
    if not subprocess.run(["bwrap", "--ro-bind", "/", "/", "true"], check=False).returncode == 0:
        sys.exit("bubblewrap does not start here")
    unittest.main()
