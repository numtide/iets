#!/usr/bin/env bash
# run_tests.sh HARNESS LIST [PART]... runs each test in a process of its own, for `build.sh test`.
#
# With PARTs, it runs only the tests that have one of them in their name. A line of LIST is `ID NAME`, then nothing,
# `ignored`, or `panics HEX`, the text that the panic has to have. SECONDS_EACH is the time limit (default: 60).
set -uo pipefail
ulimit -c 0
harness=$1 list=$2
shift 2
logs=$(mktemp -d)
trap 'rm -rf "$logs"' EXIT

wanted() {
  [ $# -gt 1 ] || return 0
  local part
  for part in "${@:2}"; do [[ $1 != *"$part"* ]] || return 0; done
  return 1
}

# The exit statuses are those of harness/main.rs, or 128 and a signal: a panic is SIGILL.
run_test() {
  local id=$1 name=$2 expected=${3:-} text status reason
  # shellcheck disable=SC2001 # bash cannot name what the pattern matched
  text=$(printf '%b' "$(sed 's/../\\x&/g' <<< "${4:-}")")
  { timeout "${SECONDS_EACH:-60}" "$harness" "$id" < /dev/null &> "$logs/$id.out"; } 2> /dev/null
  status=$?
  case $expected:$status in
    :50) return ;;
    panics:132) [[ $(tr -d '\0' < "$logs/$id.out") != *"$text"* ]] || return; reason="panicked without the text: $text" ;;
    *:50) reason="didn't panic" ;;
    *:51) reason="returned an error" ;;
    *:124) reason="timed out" ;;
    *:132) reason="panicked" ;;
    *:133) reason="ran out of stack or table space" ;;
    *) reason="ended with status $status" ;;
  esac
  { echo "---- $name: $reason"; grep -v "^timeout: the monitored" "$logs/$id.out" | tail -c 3000; } > "$logs/$id.failed"
}

total=0 ignored=0
while read -r id name expected text; do
  wanted "$name" "$@" || continue
  if [ "$expected" = ignored ]; then ignored=$((ignored + 1)); continue; fi
  total=$((total + 1))
  while [ "$(jobs -rp | wc -l)" -ge "${THREADS:-8}" ]; do wait -n; done
  run_test "$id" "$name" "$expected" "$text" &
done < "$list"
wait

shopt -s nullglob
failed=("$logs"/*.failed)
[ ${#failed[@]} = 0 ] || cat "${failed[@]}"
echo "$((total - ${#failed[@]})) passed, ${#failed[@]} failed, $ignored ignored"
[ $total -gt 0 ] && [ ${#failed[@]} = 0 ]
