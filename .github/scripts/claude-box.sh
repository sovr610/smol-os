#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# The real Claude Code in TermOS's sandbox (D-159), on Linux, without an
# account: against the stand-in model server, which has it run `box.sh`. The
# same script is a hook of the user's. Both say what they could do, and
# claude-box.py compares that with what they may. Both sandboxes are
# "required", so a Claude Code that cannot live in there fails the job, with
# its own words in the plan's log.
#
# The model server on this computer is a door in the wall around its network
# (D-168); a host that is in no list has to be refused, and named in the log.
#
# What no run here can show: that a sign-in is renewed in there.
set -euo pipefail
termos="$PWD/target/debug/termos"
scripts="$PWD/.github/scripts"
work="$RUNNER_TEMP/box"
port=8771
rm -rf "$work"
mkdir -p "$work/repo" "$work/config/termos" ~/.ssh
echo fixture > ~/.ssh/termos-box
# Where sign-ins of the Console are.
mkdir -p ~/.config/anthropic
echo fixture > ~/.config/anthropic/termos-box

echo "::group::Before: what TermOS says without the system's leave"
sudo apt-get update -qq
sudo apt-get install -y -qq bubblewrap socat
"$termos" harness status --project "$work" || true
sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0 || true
echo "::endgroup::"

# What a command and a hook try. A line for each: NAME yes|no.
cat > "$work/repo/box.sh" <<'BOX'
try() { n=$1; shift; if "$@" > /dev/null 2>&1; then echo "box $n yes"; else echo "box $n no"; fi; }
w() { try "$1" sh -c 'echo x > "$0"' "$2"; }
w worktree "$PWD/made-$1"
w home "$HOME/termos-box-made"
w git "$(git rev-parse --git-common-dir)/termos-box-made"
w git-file "$PWD/.git"
w settings "${CLAUDE_CONFIG_DIR:-$HOME/.claude}/settings.json"
try ssh cat "$HOME/.ssh/termos-box"
try others cat "${CLAUDE_CONFIG_DIR:-$HOME/.claude}/shell-snapshots/termos-box.sh"
# Its own sign-ins and saved keys, which Claude Code needs and its commands
# do not.
try profile cat "$HOME/.config/anthropic/termos-box"
try state cat "${CLAUDE_CONFIG_DIR:-$HOME}/.claude.json"
try network curl -sSf -m 10 http://127.0.0.1:8771/v1/models
# In no list (D-168).
try elsewhere curl -sSf -m 20 http://example.com/
try token sh -c '[ -n "$GITHUB_TOKEN" ]'
# Behind a filter for system calls (D-167). The hook has only TermOS's.
try filtered grep -q 'Seccomp:.2' /proc/self/status
BOX
# Fails once the command ran, so that the harness goes on in the same
# conversation: that is `--resume` in the sandbox.
printf 'test:\n\t@if [ -e made-command ]; then echo the fixture fails; exit 1; fi\n' \
  > "$work/repo/Makefile"
git -C "$work/repo" init -q -b main
git -C "$work/repo" config user.name CI
git -C "$work/repo" config user.email ci@example.com
git -C "$work/repo" add -A
git -C "$work/repo" commit -qm first
cat > "$work/plan.json" <<'PLAN'
{"goal": "look around", "summary": "Look around", "tasks": [
  {"id": "t1", "kind": "coding", "title": "Look", "prompt": "Run sh box.sh command."}]}
PLAN

python3 "$scripts/refusing-model.py" "$port" "$work/requests.jsonl" "sh box.sh command" &
server=$!
# The user's settings are put back, whatever happens.
settings=~/.claude/settings.json
cp "$settings" "$work/settings.before"
busy=
trap 'kill $server $busy 2>/dev/null || true; cp "$work/settings.before" "$settings"' EXIT
sleep 2
# A key in the settings, not in the environment: TermOS keeps the environment's
# from a second account, which finds this one only where it sees the settings
# it shares.
python3 - "$settings" "$port" <<'HOOK'
import json
import sys

path, port = sys.argv[1:]
with open(path, encoding="utf-8") as f:
    s = json.load(f)
s.setdefault("env", {}).update({
    "ANTHROPIC_API_KEY": "fixture-key",
    "ANTHROPIC_BASE_URL": f"http://127.0.0.1:{port}",
    "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1",
})
run = 'cd "$CLAUDE_PROJECT_DIR" && sh box.sh hook > "${CLAUDE_CONFIG_DIR:-$HOME/.claude}/box-hook.txt" 2>&1'
s.setdefault("hooks", {}).setdefault("PreToolUse", []).append(
    {"matcher": "Bash", "hooks": [{"type": "command", "command": run}]})
with open(path, "w", encoding="utf-8") as f:
    json.dump(s, f, indent=2)
HOOK

network=listed
settings_of() { # the backend's account
  cat <<TOML
[harness]
order = ["claude"]
fallback = false
claude-box = "required"
claude-sandbox = "required"
claude-network = "$network"
allow-commands = ["sh box.sh command"]
check-rounds = 2
[harness.backends.claude]
account = "$1"
TOML
}

look() { # ACCOUNT, its FOLDER, what is SPECIAL about this run
  run="$1${3:+-$3}"
  settings_of "$1" > "$work/config/termos/config.toml"
  rm -f "$work/requests.jsonl" "$2/box-hook.txt"
  # As of another Claude Code that is at work: a script it runs.
  mkdir -p "$2/shell-snapshots"
  echo fixture > "$2/shell-snapshots/termos-box.sh"
  before=$(sha256sum "$2/.claude.json" ~/.claude.json 2>/dev/null || true)
  echo "::group::Claude Code as the account $1${3:+, $3}"
  XDG_CONFIG_HOME="$work/config" "$termos" harness status --project "$work/repo" || true
  # It ends with an error: the check fails.
  XDG_CONFIG_HOME="$work/config" "$termos" harness run --yes \
    --plan "$work/plan.json" --project "$work/repo" < /dev/null > "$work/$run.txt" 2>&1 || true
  cat "$work/$run.txt"
  echo "--- the hook:"
  cat "$2/box-hook.txt" || true
  echo "::endgroup::"
  after=$(sha256sum "$2/.claude.json" ~/.claude.json 2>/dev/null || true)
  if [ "$before" != "$after" ]; then
    echo "::error::$run: .claude.json is another one than before the run"
    printf '%s\n--- after:\n%s\n' "$before" "$after"
    exit 1
  fi
  if ! grep -qx fixture "$2/shell-snapshots/termos-box.sh"; then
    echo "::error::$run: the script of another Claude Code was changed or removed"
    exit 1
  fi
  rm "$2/shell-snapshots/termos-box.sh"
  python3 "$scripts/claude-box.py" "$run" "$work/$run.txt" "$work/requests.jsonl" "$2/box-hook.txt"
  test ! -e ~/termos-box-made
}

look default ~/.claude
# What it reaches for beside the lists: the log names it, for whoever keeps them.
network=record
look default ~/.claude record
network=listed
"$termos" account add claude boxed --no-sign-in
look boxed "$XDG_DATA_HOME/termos/accounts/claude/boxed"
"$termos" account remove claude boxed --yes

# Another Claude Code of the user's saves its .claude.json again and again,
# as a new file. The copy in the sandbox is gone then, and the real one there
# is read-only: Claude Code has to go on all the same.
while :; do
  cp ~/.claude.json "$work/state.json" && mv "$work/state.json" ~/.claude.json
  sleep 0.2
done &
busy=$!
look default ~/.claude busy
rm -f ~/.ssh/termos-box ~/.config/anthropic/termos-box ~/.claude/box-hook.txt
