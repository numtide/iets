#!/usr/bin/env bash
# quick.sh [BIN]     all quick tests, in about a minute
# Without BIN, it builds the program with rattle, and also runs the unit tests with both compilers.
# QUICK=FOLDER (default $OUT/quick) gets NAME.txt with the output of each part and NAME.states with the state of each case.
# WAS=FOLDER, the folder of an earlier run: prints each case that was good there and is not good now.
# With several threads, some programs run a second time. NAME.starts has the reasons. Nothing in PARALLEL may do that.
set -u
. "$(dirname "$0")/lib.sh"
root=$(dirname "$tests")
export OUT=${OUT:-$root/.build} CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$root/target} THREADS=${THREADS:-6}
QUICK=${QUICK:-$OUT/quick}
mkdir -p "$QUICK"
rm -f "$QUICK"/*.{txt,states,starts}
PARALLEL="workloads nixpkgs"
start=$SECONDS

# part NAME COMMAND..    runs in the background
part() {
  local name=$1; shift
  (
    STATES=$QUICK/$name.states NIXEVAL_STARTS=$QUICK/$name.starts nice -n 15 "$@" >"$QUICK/$name.txt" 2>&1; code=$?
    printf '%-11s %-6s %s\n' "$name" "$([ $code = 0 ] && echo good || echo BAD)" "$(tail -1 "$QUICK/$name.txt")"
    exit $code
  ) &
}

finish() { local bad=0 job; for job in $(jobs -p); do wait "$job" || bad=1; done; return $bad; }

in_shell() { (cd "$root" && nix develop "$root/.." -c "$@"); }

# These read their own output again, to add it up.
rust_tests() {
  local code
  in_shell cargo test -j "$THREADS"; code=$?
  awk '/^test result/ {good += $4; bad += $6} END {print good + 0 " passed, " bad + 0 " failed"}' "$QUICK/rust.txt"
  return $code
}

rattle_tests() {
  local crate code=0
  for crate in native nixeval nixeval_cli; do (cd "$root" && tools/build.sh test "$crate") || code=1; done
  awk '/^[0-9]+ passed/ {good += $1; bad += $3} END {print good + 0 " passed, " bad + 0 " failed"}' "$QUICK/rattle.txt"
  return $code
}
export -f in_shell rust_tests rattle_tests
export root QUICK

if [ $# = 0 ]; then
  (cd "$root" && nice -n 15 tools/build.sh o3 nixeval_cli) >"$QUICK/build.txt" 2>&1 || { grep -v ^note "$QUICK/build.txt"; exit 1; }
  bin=$OUT/nixeval_cli.o3
  part rust bash -c rust_tests
  part rattle bash -c rattle_tests
else
  bin=$(full_path "$1")
fi
part semantics "$tests/semantics/run.sh" check "$bin"
part recorded "$tests/recorded.sh" "$bin"
part lang-nix "$tests/lang.sh" "$bin" nix
part lang-iets "$tests/lang.sh" "$bin" iets
part cli "$tests/cli/run.sh" check "$bin"
part review "$tests/review/run.sh" check "$bin"
part caches env CASES=caches "$tests/review/run.sh" check "$bin"
part workloads "$tests/workloads.sh" "$bin"
part nixpkgs "$tests/nixpkgs.sh" sample "$bin"
finish; bad=$?

if [ -n "${WAS:-}" ]; then
  worse=$(LC_ALL=C comm -13 <(cat "$QUICK"/*.states | grep '^ok ' | cut -d' ' -f2- | LC_ALL=C sort) \
    <(cat "$WAS"/*.states | grep '^ok ' | cut -d' ' -f2- | LC_ALL=C sort))
  [ -z "$worse" ] || { echo "good before and not now:"; sed 's/^/  /' <<<"$worse"; }
fi
for name in $PARALLEL; do
  if grep "new start" "$QUICK/$name.starts" 2>/dev/null | sort | uniq -c | grep .; then echo "in $name"; bad=1; fi
done
echo "$((SECONDS - start)) s. The details are in $QUICK"
exit $bad
