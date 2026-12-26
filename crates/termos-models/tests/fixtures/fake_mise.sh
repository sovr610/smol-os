#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# A stand-in for mise: `install-into TOOL DIR` puts a llama-server into DIR
# that holds the tool's name.
[ "$1" = install-into ] || { echo "unexpected: $*" >&2; exit 2; }
case "$2" in
*broken*)
  mkdir -p "$3" && echo half > "$3/half"
  echo "no such asset" >&2
  exit 1
  ;;
*cuda*) mkdir -p "$3/cudart-libraries" ;;
esac
mkdir -p "$3" && echo "# $2" > "$3/llama-server"
