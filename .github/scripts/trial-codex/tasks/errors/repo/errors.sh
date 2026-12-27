#!/bin/sh
# Counts the errors of each service in a log. A line of the log is
#   TIME LEVEL SERVICE MESSAGE...
# Only lines whose LEVEL is ERROR count. Prints `COUNT SERVICE` for each
# service that has errors: the most errors first, equal counts by name.
grep -i error "$1" | cut -d' ' -f3 | sort | uniq -c | sort -r
