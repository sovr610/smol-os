#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# A runner for the trial (.github/workflows/trial-codex-local.yml): folders of
# their own for TermOS and Codex, the sandbox both use, Codex installed by
# TermOS as a user would, and TermOS's build of llama.cpp.
#
# Usage: setup.sh TERMOS TRIAL_DIR [CODEX_VERSION]
# Writes the environment of the later steps to $GITHUB_ENV.
set -euo pipefail
termos="$(realpath "${1:?the termos binary}")"
dir="${2:?the folder of the trial}"
version="${3:-}"
chmod +x "$termos"

mkdir -p "$dir/out/logs" "$dir/run"
chmod 700 "$dir/run"
export TRIAL_DIR="$dir" TRIAL_TERMOS="$termos"
export XDG_CONFIG_HOME="$dir/config" XDG_STATE_HOME="$dir/state" XDG_DATA_HOME="$dir/data"
export XDG_RUNTIME_DIR="$dir/run" HF_HUB_CACHE="$dir/hub" CODEX_HOME="$dir/codex"
if [ -n "${GITHUB_ENV:-}" ]; then
  for name in TRIAL_DIR TRIAL_TERMOS XDG_CONFIG_HOME XDG_STATE_HOME XDG_DATA_HOME \
    XDG_RUNTIME_DIR HF_HUB_CACHE CODEX_HOME; do
    echo "$name=${!name}" >> "$GITHUB_ENV"
  done
fi

# bubblewrap for the commands of both agents; Ubuntu 24.04 lets it start only
# without this rule. strace shows where Codex connects to.
sudo apt-get update -qq
sudo apt-get install -y -qq bubblewrap strace
sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0 || true

# A model has up to 12 GB.
if [ "$(df --output=avail -BG "$dir" | tail -n 1 | tr -dc 0-9)" -lt 30 ]; then
  sudo rm -rf /usr/local/lib/android /usr/share/dotnet /opt/ghc /usr/local/.ghcup
fi
df -h "$dir"
free -m

try() {
  for wait in 10 30 60; do
    "$@" && return 0
    echo "again in $wait s: $*" >&2
    sleep "$wait"
  done
  "$@"
}
try "$termos" agent install "codex${version:+@$version}"
"$termos" agent status
"$XDG_DATA_HOME/termos/bin/codex" --version
grep -q "mcp_servers.termos" "$CODEX_HOME/config.toml"
try "$termos" models setup
"$termos" sandbox status
