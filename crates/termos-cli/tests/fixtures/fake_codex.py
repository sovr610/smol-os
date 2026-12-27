#!/usr/bin/env python3
"""A stand-in for Codex CLI on a model on this computer.

It writes down how it was started, one JSON object a line in $FAKE_CODEX/calls:
its arguments, its environment, the settings of its `-c` options and the
catalog of models they name. Then it asks the model once, as they say, and
prints the answer. With a file `twice` in that folder it asks again once there
is a file `again`. $FAKE_CODEX/version is what `--version` says.
"""
import json
import os
import sys
import time
import urllib.error
import urllib.request

HERE = os.environ["FAKE_CODEX"]


def read(name, otherwise=""):
    try:
        with open(os.path.join(HERE, name), encoding="utf-8") as f:
            return f.read()
    except FileNotFoundError:
        return otherwise


def toml(value):
    """A text or a number, as TermOS writes them."""
    return value[1:-1] if value.startswith("'") else json.loads(value)


args = sys.argv[1:]
if args == ["--version"]:
    print("codex-cli " + read("version", "0.180.0").strip())
    sys.exit()

settings, named, command = {}, [], None
for option, value in zip(args, args[1:] + [""]):
    if option == "-c":
        key, value = value.split("=", 1)
        settings[key] = toml(value)
    elif option in ("-m", "--model"):
        named.append((command, value))
    elif option in ("exec", "resume"):
        command = option
# As the real one: once before the command and once after it, which counts more,
# and each more than a setting.
if len(named) != len({where for where, _ in named}):
    print("error: the argument '--model <MODEL>' cannot be used multiple times", file=sys.stderr)
    sys.exit(2)
if named:
    settings["model"] = named[-1][1]
call = {"args": args, "settings": settings, "env": dict(os.environ), "cwd": os.getcwd()}
if "model_catalog_json" in settings:
    with open(settings["model_catalog_json"], encoding="utf-8") as f:
        call["catalog"] = json.load(f)
with open(os.path.join(HERE, "calls"), "a", encoding="utf-8") as f:
    f.write(json.dumps(call) + "\n")


def ask(words):
    provider = "model_providers." + settings["model_provider"] + "."
    body = {"model": settings["model"], "stream": True, "input": [
        {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "Be brief."}]},
        {"type": "message", "role": "user", "content": [{"type": "input_text", "text": words}]}]}
    request = urllib.request.Request(
        settings[provider + "base_url"] + "/responses", json.dumps(body).encode(),
        {"Content-Type": "application/json",
         "Authorization": "Bearer " + os.environ[settings[provider + "env_key"]]})
    try:
        with urllib.request.urlopen(request) as answer:
            for line in answer:
                if line.startswith(b"data: "):
                    event = json.loads(line[6:])
                    if event["type"] == "response.failed":
                        print("failed:", event["response"]["error"], flush=True)
                    if event["type"] == "response.output_item.done":
                        print("said:", event["item"]["content"][0]["text"], flush=True)
    except urllib.error.HTTPError as e:
        print("refused:", e.code, e.read().decode(), flush=True)


if "model_provider" in settings:
    ask("hello")
    if os.path.exists(os.path.join(HERE, "twice")):
        while not os.path.exists(os.path.join(HERE, "again")):
            time.sleep(0.02)
        ask("hello again")
