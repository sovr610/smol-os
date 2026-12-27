# SPDX-License-Identifier: GPL-3.0-or-later
"""What the steps of the trial share (`.github/workflows/trial-codex-local.yml`:
Codex CLI on a local model): starting Codex and TermOS's own agent, finding the
llama-server that TermOS started, the coding tasks, and writing down results.

A failure of Codex or of a model is a result (`result`). Only what makes the
trial itself worthless ends a job (`broken`).

The environment (`setup.sh` sets it): TRIAL_DIR is the folder for everything,
TRIAL_TERMOS the `termos` binary, TRIAL_CONTEXT the context in tokens.
"""

import atexit
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
from pathlib import Path

import standin

HERE = Path(__file__).resolve().parent
ROOT = Path(os.environ.get("TRIAL_DIR") or tempfile.gettempdir()) / "."
OUT = ROOT / "out"
REPO = ROOT / "work" / "repo"
CONFIG = ROOT / "config.toml"
CONTEXT = int(os.environ.get("TRIAL_CONTEXT") or 32768)
TERMOS = os.environ.get("TRIAL_TERMOS") or "termos"
CODEX = os.environ.get("TRIAL_CODEX") or os.path.join(
    os.environ.get("XDG_DATA_HOME") or "", "termos/bin/codex")

# Values that must not be in the logs we keep (the router's token, the key of
# llama-server): both are new at each start and die with the runner.
SECRETS = set()

WRITING = threading.Lock()


def masked(text):
    for secret in SECRETS:
        text = text.replace(secret, "[key]")
    return text


@atexit.register
def clean():
    """Masks what is left in the files that are kept."""
    for path in OUT.rglob("*") if OUT.is_dir() and SECRETS else []:
        if path.is_file():
            text = path.read_text(encoding="utf-8", errors="replace")
            if masked(text) != text:
                path.write_text(masked(text), encoding="utf-8")


def say(text):
    print(masked(str(text)), flush=True)


def broken(why):
    say(f"::error::the trial is broken: {why}")
    sys.exit(1)


def result(step, case, outcome, detail="", **more):
    """One line for the report. `outcome`: works, fails or info."""
    OUT.mkdir(parents=True, exist_ok=True)
    entry = {"step": step, "case": case, "outcome": outcome, "detail": masked(str(detail)), **more}
    with WRITING, open(OUT / "results.jsonl", "a", encoding="utf-8") as f:
        f.write(json.dumps(entry) + "\n")
    say(f"\n== RESULT {step} / {case}: {outcome.upper()}{' - ' + str(detail) if detail else ''}")


def short(text, most=300):
    text = " ".join(str(text).split())
    return text if len(text) <= most else text[:most] + "…"


def run(args, limit, cwd=None, env=None, stdin="", log=None):
    """Runs a program in a process group of its own, for `limit` seconds at
    most. Its output comes as (second, line)."""
    began = time.monotonic()
    p = subprocess.Popen(args, cwd=cwd, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                         stderr=subprocess.PIPE, text=True, encoding="utf-8", errors="replace",
                         start_new_session=True)
    lines, errors = [], []

    def read(stream, into):
        for line in stream:
            into.append((round(time.monotonic() - began, 1), line.rstrip("\n")))

    threads = [threading.Thread(target=read, args=a, daemon=True)
               for a in ((p.stdout, lines), (p.stderr, errors))]
    for t in threads:
        t.start()
    try:
        p.stdin.write(stdin)
        p.stdin.close()
    except BrokenPipeError:
        pass
    late = False
    try:
        p.wait(timeout=limit)
    except subprocess.TimeoutExpired:
        late = True
    seconds = round(time.monotonic() - began, 1)
    # Also what it left running.
    for sig in (signal.SIGTERM, signal.SIGKILL):
        try:
            os.killpg(p.pid, sig)
        except (ProcessLookupError, PermissionError):
            break
        try:
            p.wait(timeout=5)
        except subprocess.TimeoutExpired:
            pass
    for t in threads:
        t.join(timeout=5)
    if log:
        log = Path(log)
        log.parent.mkdir(parents=True, exist_ok=True)
        log.write_text(masked("".join(f"{at:7.1f} {line}\n" for at, line in lines)
                              + "".join(f"{at:7.1f} [stderr] {line}\n" for at, line in errors)),
                       encoding="utf-8")
    return {"exit": p.returncode, "seconds": seconds, "late": late, "lines": lines,
            "errors": errors}


# Codex

def catalog(slugs, base):
    """Codex's catalog of models for `slugs`, with `base` as its base prompt:
    without one, Codex takes a model it does not know for one with 272,000
    tokens of context."""
    path = ROOT / "catalog.json"
    path.write_text(json.dumps({"models": [{
        "slug": slug, "display_name": slug, "description": None, "context_window": CONTEXT,
        "shell_type": "unified_exec", "visibility": "list", "supported_in_api": True,
        "priority": 0, "base_instructions": base,
        "truncation_policy": {"mode": "bytes", "limit": 10000}, "input_modalities": ["text"],
        "support_verbosity": False, "supported_reasoning_levels": [],
        "experimental_supported_tools": [],
    } for slug in slugs]}), encoding="utf-8")
    return path


# What leaves out more of Codex's own tools (goals, and questions to the user),
# and lets it wait for an MCP server longer than a second.
LEAN = ["features.goals=false", "tools.experimental_request_user_input.enabled=false",
        "mcp_optional_startup_grace_ms=0"]


def codex_args(url, model, options=(), mcp=True, with_catalog=True, resume=None, cwd=None):
    """Codex's arguments: those of TermOS's harness, and a provider and a
    catalog for this run alone. The user's config.toml stays as it is."""
    settings = [
        'model_provider="termos-local"',
        'model_providers.termos-local.name="TermOS"',
        f'model_providers.termos-local.base_url="{url}/v1"',
        'model_providers.termos-local.env_key="TRIAL_MODEL_KEY"',
        'web_search="disabled"', "agents.enabled=false",
        f'model_catalog_json="{ROOT / "catalog.json"}"' if with_catalog
        else f"model_context_window={CONTEXT}",
        *options,
    ]
    if not mcp:
        settings.append("mcp_servers.termos.enabled=false")
    args = [CODEX, "exec", "--json", "--skip-git-repo-check", "--cd", str(cwd or REPO),
            "--sandbox", "workspace-write", "--model", model]
    for s in settings:
        args += ["-c", s]
    return args + (["resume", resume] if resume else []) + ["-"]


def codex(prompt, url, model, limit, name, key="none", env=None, before=(), **how):
    """One run of `codex exec`, and what came of it. `before`: a program to
    start it with."""
    cwd = Path(how.get("cwd") or REPO)
    cwd.mkdir(parents=True, exist_ok=True)
    env = {**os.environ, **(env or {}), "TRIAL_MODEL_KEY": key}
    ran = run([*before, *codex_args(url, model, **how)], limit, cwd, env, prompt,
              OUT / "logs" / f"{name}.log")
    out = {"exit": ran["exit"], "seconds": ran["seconds"], "late": ran["late"], "thread": None,
           "completed": False, "problems": [], "answer": "", "commands": 0, "mcp": [],
           "changes": 0, "usage": None}
    for _, line in ran["lines"]:
        try:
            event = json.loads(line)
        except ValueError:
            continue
        kind, item = event.get("type"), event.get("item") or {}
        if kind == "thread.started":
            out["thread"] = event.get("thread_id")
        elif kind == "turn.completed":
            out["completed"], out["usage"] = True, event.get("usage")
        elif kind == "turn.failed":
            out["problems"].append((event.get("error") or {}).get("message") or "failed")
        elif kind == "error":
            out["problems"].append(event.get("message") or "error")
        elif kind == "item.completed":
            what = item.get("type")
            if what == "agent_message":
                out["answer"] = item.get("text") or ""
            elif what == "command_execution":
                out["commands"] += 1
            elif what == "file_change":
                out["changes"] += 1
            elif what == "mcp_tool_call":
                error = (item.get("error") or {}).get("message")
                out["mcp"].append({"tool": item.get("tool"), "status": item.get("status"),
                                   "error": error})
            elif what == "error":
                say(f"   Codex notes: {short(item.get('message'))}")
    if ran["late"]:
        out["problems"].append(f"stopped after {limit} s")
    if not ran["lines"]:
        # It did not even begin: its last words are on stderr.
        last = " / ".join(line for _, line in ran["errors"][-4:])
        out["problems"].append(f"it said nothing (exit {ran['exit']}): {last}")
    say(f"   codex {name}: {out['seconds']} s, exit {out['exit']}, "
        f"{'turn completed' if out['completed'] else 'turn NOT completed'}, "
        f"{out['commands']} commands, {len(out['mcp'])} MCP calls, "
        f"{out['changes']} file changes, usage {out['usage']}")
    for p in dict.fromkeys(out["problems"]):
        say(f"   problem: {short(p, 700)}")
    if out["answer"]:
        say(f"   answer: {short(out['answer'])}")
    return out


def base_prompt():
    """Codex's own base prompt for a model it does not know: what it sends first
    to a stand-in that takes everything."""
    record = ROOT / "first.jsonl"
    record.unlink(missing_ok=True)
    backend = standin.serve(record=record, lenient=True)
    threading.Thread(target=backend.serve_forever, daemon=True).start()
    fresh(REPO)
    codex("Say hello.", f"http://127.0.0.1:{backend.server_address[1]}", "trial/answer", 180,
          "first", with_catalog=False)
    backend.shutdown()
    bodies = recorded(record)
    if not bodies:
        broken("Codex sent the stand-in no request (logs/first.log)")
    for item in bodies[0].get("input") or []:
        words = "\n".join(c.get("text") or "" for c in item.get("content") or []
                          if isinstance(c, dict))
        if item.get("role") == "developer" and len(words) > 1000:
            return words
    broken("Codex's first request has no base prompt")


def recorded(record):
    """The bodies of the requests for an answer in a stand-in's record."""
    if not record.is_file():
        return []
    entries = [json.loads(line) for line in record.read_text(encoding="utf-8").splitlines()]
    return [json.loads(e["body"]) for e in entries if e["path"] == "/v1/responses"]


def why(ran):
    """In words, what a run of Codex came to."""
    problems = list(dict.fromkeys(ran["problems"]))
    return short(problems[-1] if problems else ran["answer"], 500)


# The model: TermOS's router, and the llama-server it starts

def get(url, key=None, body=None, limit=60):
    """An answer as text; an error's text, too. Raises when nobody answers."""
    request = urllib.request.Request(url, headers={"Content-Type": "application/json"})
    if key:
        request.add_header("Authorization", f"Bearer {key}")
    data = json.dumps(body).encode() if body is not None else None
    try:
        # Not through a proxy of the environment.
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        with opener.open(request, data, timeout=limit) as answer:
            return answer.status, answer.read().decode("utf-8", "replace")
    except urllib.error.HTTPError as e:
        return e.code, e.read().decode("utf-8", "replace")


def config(model=None, minutes=10, more=""):
    """TermOS's config: the context, and for the harness its own agent on the
    local model, unattended, in the folder itself, with every command that it
    may run without a question."""
    agent = f'''
[agents.providers.local]
kind = "local"

[agents.profiles.default]
provider = "local"

[harness]
order = ["local"]
fallback = false
worktrees = false
checks = false
budget-usd = 0.0
task-minutes = {minutes}
allow-commands = ["*"]

[harness.backends.local]
models = {{ frontier = "{model}", balanced = "{model}", fast = "{model}" }}
[harness.backends.claude]
disabled = true
[harness.backends.codex]
disabled = true
''' if model else ""
    # `more` first: what belongs in [models].
    CONFIG.write_text(f"[models]\ncontext = {CONTEXT}\n{more}{agent}", encoding="utf-8")


def termos(*args, limit=1800, env=None):
    ran = run([TERMOS, "--config", str(CONFIG), *args], limit, env=env)
    text = "\n".join(line for _, line in ran["lines"] + ran["errors"])
    return ran["exit"], text


class Router:
    """`termos models serve`, and the llama-server of each model."""

    def __init__(self):
        log = open(OUT / "logs" / "router.log", "a", encoding="utf-8")
        self.process = subprocess.Popen([TERMOS, "--config", str(CONFIG), "models", "serve"],
                                        stdin=subprocess.DEVNULL, stdout=log, stderr=log,
                                        start_new_session=True)
        atexit.register(self.stop)
        end = time.monotonic() + 60
        while time.monotonic() < end:
            for file in Path(os.environ["XDG_RUNTIME_DIR"]).rglob("models.json"):
                try:
                    at = json.loads(file.read_text(encoding="utf-8"))
                    self.url, self.token = at["url"].removesuffix("/v1"), at["token"]
                    if get(f"{self.url}/health", limit=5)[0] == 200:
                        SECRETS.add(self.token)
                        return
                except (OSError, ValueError, KeyError):
                    pass
            if self.process.poll() is not None:
                break
            time.sleep(0.5)
        broken("TermOS's model router did not start (logs/router.log)")

    def models(self):
        return [m["id"] for m in json.loads(get(f"{self.url}/v1/models", self.token)[1])["data"]]

    def id_of(self, wanted):
        """The id the router gives a model, for `repo:file` as it was pulled."""
        repo, _, file = wanted.partition(":")
        found = [m for m in self.models() if m == repo or m.startswith(repo + ":")]
        exact = [m for m in found if m.lower() == f"{repo}:{file}".lower()]
        if not found:
            broken(f"{wanted} is not among the downloaded models: {self.models()}")
        return (exact or found)[0]

    def load(self, model):
        """Loads `model` with a first question."""
        began = time.monotonic()
        status, text = get(f"{self.url}/v1/chat/completions", self.token, {
            "model": model, "max_tokens": 8,
            "messages": [{"role": "user", "content": "Say hello."}]}, limit=1800)
        if status != 200:
            broken(f"{model} does not answer: {status} {short(text, 1500)}")
        say(f"{model} is loaded and answers, after {time.monotonic() - began:.0f} s")
        return self.server(model)

    def server(self, model):
        """The address and the key of the llama-server that runs `model`. TermOS
        tells nobody the key; the runner's user may read it in its process."""
        for p in Path("/proc").iterdir():
            if not p.name.isdigit():
                continue
            try:
                args = (p / "cmdline").read_bytes().decode("utf-8", "replace").split("\0")
                if "--alias" not in args or args[args.index("--alias") + 1] != model:
                    continue
                env = (p / "environ").read_bytes().decode("utf-8", "replace").split("\0")
            except (OSError, IndexError):
                continue
            key = next((v[14:] for v in env if v.startswith("LLAMA_API_KEY=")), None)
            if key and "--port" in args:
                SECRETS.add(key)
                return f"http://127.0.0.1:{args[args.index('--port') + 1]}", key, args
        return None

    def stop(self):
        if self.process.poll() is None:
            termos("models", "stop", limit=60)
            try:
                self.process.wait(timeout=30)
            except subprocess.TimeoutExpired:
                os.killpg(self.process.pid, signal.SIGTERM)
        # Its log is TermOS's own; llama-server's words are in it.
        for log in Path(os.environ["XDG_STATE_HOME"]).rglob("models.log*"):
            text = log.read_text(encoding="utf-8", errors="replace")
            (OUT / "logs" / f"termos-{log.name}").write_text(masked(text[-3_000_000:]),
                                                            encoding="utf-8")


def counts(server):
    """What llama-server has read and said so far, in tokens."""
    url, key, _ = server
    out = {}
    try:
        for line in get(f"{url}/metrics", key, limit=30)[1].splitlines():
            name, _, value = line.partition(" ")
            if name.startswith("llamacpp:"):
                out[name[9:]] = float(value)
    except (OSError, ValueError):
        pass
    return out


def settled(server, most=90):
    """Waits until llama-server works on nothing any more: after a run that was
    stopped it may go on for a moment, and the next one would wait for it."""
    url, key, _ = server
    end = time.monotonic() + most
    while time.monotonic() < end:
        try:
            slots = json.loads(get(f"{url}/slots", key, limit=30)[1])
            if not isinstance(slots, list) or not any(s.get("is_processing") for s in slots):
                return
        except (OSError, ValueError):
            pass
        time.sleep(2)
    say("llama-server still works on something")


def used(before, after):
    """Tokens and seconds between two `counts`."""
    names = {"read": "prompt_tokens_total", "said": "tokens_predicted_total",
             "read_seconds": "prompt_seconds_total", "said_seconds": "tokens_predicted_seconds_total"}
    return {k: round(after[n] - before.get(n, 0), 1) for k, n in names.items() if n in after}


SESSION = "lighthouse"


def desktop():
    """A TermOS session for the tools of its MCP server to see."""
    status, text = termos("new", "-d", "-s", SESSION, limit=60)
    if status != 0:
        broken(f"TermOS did not start a session: {short(text, 1000)}")
    atexit.register(lambda: termos("kill-server", limit=30))


def audited(tool):
    """Whether TermOS's audit logs have a call of `tool` by Codex."""
    for log in Path(os.environ["XDG_STATE_HOME"]).rglob("mcp-*.jsonl"):
        text = log.read_text(encoding="utf-8", errors="replace")
        if "codex" in text.split("\n", 1)[0] and f'"{tool}"' in text:
            return True
    return False


# TermOS's own agent

def own_agent(prompt, limit, name):
    """One task with TermOS's agent, through the harness, which lets it change
    files and run commands with nobody there."""
    plan = ROOT / "plan.json"
    title = short(prompt, 60)
    plan.write_text(json.dumps({"goal": title, "summary": title, "tasks": [
        {"id": "t1", "kind": "coding", "title": title, "prompt": prompt, "backend": "local"}]}),
        encoding="utf-8")
    ran = run([TERMOS, "--config", str(CONFIG), "harness", "run", "--yes", "--trust",
               "--plan", str(plan), "--project", str(REPO)], limit, REPO,
              log=OUT / "logs" / f"{name}.log")
    lines = [line for _, line in ran["lines"]]
    text = "\n".join(lines)
    tokens = re.search(r"tasks done · (\d+) tokens", text)
    out = {"exit": ran["exit"], "seconds": ran["seconds"], "late": ran["late"],
           "completed": "1 of 1 tasks done" in text, "problems": [], "commands": 0, "answer": "",
           "usage": {"tokens": int(tokens[1])} if tokens else None}
    for line in lines:
        if line.startswith("[t1] failed"):
            out["problems"].append(line[5:])
            out["late"] |= "[harness] task-minutes" in line
        elif line.startswith("[t1] · run_command"):
            out["commands"] += 1
        elif line.startswith("[t1] done in"):
            out["answer"] = line[5:]
    if ran["late"]:
        out["problems"].append(f"stopped after {limit} s")
    elif not out["completed"] and not out["problems"]:
        last = " / ".join(line for _, line in (ran["errors"] or ran["lines"])[-4:])
        out["problems"].append(f"exit {ran['exit']}: {last}")
    say(f"   termos {name}: {out['seconds']} s, exit {out['exit']}, "
        f"{'done' if out['completed'] else 'NOT done'}, {out['commands']} commands")
    for p in out["problems"]:
        say(f"   problem: {short(p, 700)}")
    return out


# The tasks

def tasks():
    return sorted(p.name for p in (HERE / "tasks").iterdir() if p.is_dir())


def prompt_of(task):
    folder = HERE / "tasks" / task
    test = (folder / "test.txt").read_text(encoding="utf-8").strip()
    words = (folder / "prompt.txt").read_text(encoding="utf-8").strip()
    return (f"{words}\n\nThe test is started with `{test}` in this folder. Do not change the "
            "test. When it passes, you are done: say so in one sentence.\n")


def fresh(folder):
    """An empty folder at the same place each time: its path is in the prompt,
    and the model has to read less when that stays the same."""
    shutil.rmtree(folder, ignore_errors=True)
    folder.mkdir(parents=True)
    return folder


def lay_out(task):
    """The task's repository, with one commit."""
    fresh(REPO)
    shutil.copytree(HERE / "tasks" / task / "repo", REPO, dirs_exist_ok=True)
    for args in (["init", "-q", "-b", "main"], ["add", "-A"], ["commit", "-qm", "The project"]):
        subprocess.run(["git", "-c", "user.name=Trial", "-c", "user.email=trial@example.com", *args],
                       cwd=REPO, check=True)


def judge(task):
    """Whether the test passes, run here on a copy with the test as it was."""
    with tempfile.TemporaryDirectory() as base:
        copy = Path(base) / "repo"
        shutil.copytree(REPO, copy, symlinks=True, ignore=shutil.ignore_patterns(".git"))
        for test in (HERE / "tasks" / task / "repo").glob("test*"):
            shutil.copy(test, copy / test.name)
        command = (HERE / "tasks" / task / "test.txt").read_text(encoding="utf-8").strip()
        ran = run(["sh", "-c", command], 60, copy, {"PATH": os.environ["PATH"], "HOME": base})
        last = " / ".join(line for _, line in (ran["lines"] + ran["errors"])[-6:])
        return ran["exit"] == 0 and not ran["late"], short(last, 400)


def git_diff():
    ran = subprocess.run(["git", "diff", "HEAD"], cwd=REPO, capture_output=True, text=True,
                         errors="replace", check=False)
    return ran.stdout
