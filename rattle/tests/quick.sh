#!/usr/bin/env bash
# quick.sh [BIN]     all quick tests, in less than a minute
# Without BIN, it builds the program with rattle, and also runs the unit tests with both compilers.
# QUICK=FOLDER (default $OUT/quick) gets NAME.txt with the output of each part and NAME.states with the state of each case.
# A part is good if each case is `ok` or has the state that is in the file `known`. The file `starts` has the cases that may
# have the state `again`.
# PARTS="cli edits" runs only these parts.
# WAS=FOLDER, the folder of an earlier run: prints each case that was good there and is not good now.
# KNOWN=FILE has more lines for the file `known`.
# The settings NIXEVAL_* and OPTIONS="--check all" are for each evaluation: OPTIONS go in front of its arguments.
set -u
. "$(dirname "$0")/lib.sh"
root=$(dirname "$tests")
export OUT=${OUT:-$root/.build} CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$root/target} THREADS=${THREADS:-6}
QUICK=${QUICK:-$OUT/quick}
mkdir -p "$QUICK"
rm -f "$QUICK"/*.{txt,states,new}
start=$SECONDS

# part NAME COMMAND..    runs in the background
part() {
  local name=$1; shift
  [[ " ${PARTS:-$name} " = *" $name "* ]] || return 0
  (
    STATES=$QUICK/$name.states nice -n 15 "$@" >"$QUICK/$name.txt" 2>&1; code=$?
    # Status 1 is a difference. All others say that the part did not do its work.
    if [ $code = 1 ] && [ -s "$QUICK/$name.states" ]; then
      grep -v '^ok ' "$QUICK/$name.states" | LC_ALL=C sort | LC_ALL=C comm -23 - "$known" >"$QUICK/$name.new"
      [ -s "$QUICK/$name.new" ] || code=0
    fi
    printf '%-11s %-6s %s\n' "$name" "$([ $code = 0 ] && echo good || echo BAD)" "$(tail -1 "$QUICK/$name.txt")"
    [ ! -s "$QUICK/$name.new" ] || sed 's/^/    /' "$QUICK/$name.new" | head -"${LINES_MAX:-20}"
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

known=$SCRATCH/known
{ grep -hv '^#' "$tests/known" ${KNOWN:-}; sed '/^#/d; s/^/again /' "$tests/starts"; } | LC_ALL=C sort >"$known"
if [ $# = 0 ]; then
  (cd "$root" && nice -n 15 tools/build.sh o3 nixeval_cli) >"$QUICK/build.txt" 2>&1 || { grep -v ^note "$QUICK/build.txt"; exit 1; }
  bin=$OUT/nixeval_cli.o3
  part rust bash -c rust_tests
  part rattle bash -c rattle_tests
else
  bin=$(full_path "$1")
fi
bin=$(with_options "$bin")
part semantics "$tests/semantics/run.sh" check "$bin"
part lang-nix "$tests/lang.sh" "$bin" nix
part lang-iets "$tests/lang.sh" "$bin" iets
part cli "$tests/cli/run.sh" check "$bin"
part builtins "$tests/builtins.sh" "$bin"
part review "$tests/review/run.sh" check "$bin"
part caches env CASES=caches "$tests/review/run.sh" check "$bin"
part ways "$tests/ways/run.sh" check "$bin"
part garbage "$tests/garbage/run.sh" check "$bin"
part edits "$tests/edits/run.sh" "$bin"
part workloads "$tests/workloads.sh" "$bin"
part nixpkgs "$tests/nixpkgs.sh" sample "$bin"
part ahead env SOME=yes WAYS=8 "$(python_path)" "$tests/ahead/table.py" check "$bin"
[ "$(jobs -p)" ] || { echo "there is no part $PARTS"; exit 2; }
finish; bad=$?

all_states() { cat "$1"/*.states 2>/dev/null | LC_ALL=C sort; }
healed=$(all_states "$QUICK" | sed -n 's/^ok //p' | LC_ALL=C comm -12 - <(grep -v '^#' "$tests/known" | cut -d' ' -f2- | LC_ALL=C sort))
[ -z "$healed" ] || { echo "ok now, but still in the file 'known':"; sed 's/^/    /' <<<"$healed"; }
if [ -n "${WAS:-}" ]; then
  worse=$(LC_ALL=C comm -13 <(all_states "$QUICK" | grep '^ok ') <(all_states "$WAS" | grep '^ok '))
  [ -z "$worse" ] || { echo "good before and not now:"; sed 's/^/    /' <<<"$worse"; }
fi
echo "$((SECONDS - start)) s. The details are in $QUICK"
exit $bad
