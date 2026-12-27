#!/bin/sh
# Tests errors.sh.
dir=$(mktemp -d)
failed=0
check() {
  got=$(sh errors.sh "$dir/log" 2>&1)
  if [ "$got" = "$1" ]; then
    echo "ok: $2"
  else
    echo "FAILED: $2: expected:"
    echo "$1"
    echo "got:"
    echo "$got"
    failed=1
  fi
}
cat > "$dir/log" <<'LOG'
10:00 INFO web started
10:01 ERROR web no answer
10:02 ERROR db locked
10:03 ERROR web no answer
LOG
check "2 web
1 db" "the most first, without spaces in front"
cat > "$dir/log" <<'LOG'
10:00 INFO mail no error so far
10:01 WARN web ERROR page shown
10:02 ERROR db locked
LOG
check "1 db" "only the level counts"
{
  i=0
  while [ $i -lt 10 ]; do echo "10:00 ERROR web no answer"; i=$((i + 1)); done
  i=0
  while [ $i -lt 9 ]; do echo "10:00 ERROR db locked"; i=$((i + 1)); done
  echo "10:01 ERROR mail full"
  echo "10:01 ERROR auth expired"
} > "$dir/log"
check "10 web
9 db
1 auth
1 mail" "numbers in order, equal ones by name"
rm -r "$dir"
exit $failed
