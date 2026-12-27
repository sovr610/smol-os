#!/bin/sh
# Tests total.sh.
dir=$(mktemp -d)
failed=0
check() {
  got=$(sh total.sh "$dir/in.csv" 2>&1)
  if [ "$got" = "$1" ]; then
    echo "ok: $2"
  else
    echo "FAILED: $2: expected $1, got: $got"
    failed=1
  fi
}
printf 'name,date,amount\nrent,2026-01-02,700\nfood,2026-01-03,45\n' > "$dir/in.csv"
check 745 "a heading and two lines"
printf 'name,date,amount\nrent,2026-01-02,700\n\nfood,2026-01-03,45\n' > "$dir/in.csv"
check 745 "an empty line"
printf 'name,date,amount\nrent,2026-01-02,700\nfood,2026-01-03,45' > "$dir/in.csv"
check 745 "no line end after the last line"
printf 'name,date,amount\n' > "$dir/in.csv"
check 0 "a heading only"
rm -r "$dir"
exit $failed
