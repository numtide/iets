#!/usr/bin/env bash
# quick.sh [BIN]     all quick tests, in less than a minute
# Without BIN, it builds the program, and also runs the unit tests.
# QUICK=FOLDER (default $OUT/quick) gets NAME.txt with the output of each part and NAME.states with the state of each case.
# A part is good if each case is `ok` or `order`, or has the state that is in the file `known`. The file `starts` has the cases that may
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

# `jobs -p` does not list a job that has ended.
jobs=()
# part NAME COMMAND..    runs in the background
part() {
  local name=$1; shift
  [[ " ${PARTS:-$name} " = *" $name "* ]] || return 0
  (
    STATES=$QUICK/$name.states nice -n 15 "$@" >"$QUICK/$name.txt" 2>&1; code=$?
    # Status 1 is a difference, and 3 says that something is missing. All others say that the part did not do its work.
    if [ $code = 1 ] && [ -s "$QUICK/$name.states" ]; then
      grep -vE '^(ok|order) ' "$QUICK/$name.states" | LC_ALL=C sort | LC_ALL=C comm -23 - "$known" >"$QUICK/$name.new"
      [ -s "$QUICK/$name.new" ] || code=0
    fi
    case $code in 0) word=good ;; 3) word="not run" ;; *) word=BAD ;; esac
    printf '%-11s %-6s %s\n' "$name" "$word" "$(tail -1 "$QUICK/$name.txt")"
    [ ! -s "$QUICK/$name.new" ] || sed 's/^/    /' "$QUICK/$name.new" | head -"${LINES_MAX:-20}"
    exit $code
  ) &
  jobs+=($!)
}

finish() {
  local bad=0 job
  for job in "${jobs[@]}"; do
    wait "$job"
    case $? in 0) ;; 3) [ $bad != 0 ] || bad=3 ;; *) bad=1 ;; esac
  done
  return $bad
}

in_shell() { (cd "$root" && nix develop "$root/.." -c "$@"); }

# It reads its own output again, to add it up.
unit_tests() {
  local code
  in_shell cargo test -j "$THREADS"; code=$?
  awk '/^test result/ {good += $4; bad += $6} END {print good + 0 " passed, " bad + 0 " failed"}' "$QUICK/units.txt"
  return $code
}
export -f in_shell unit_tests
export root QUICK

known=$SCRATCH/known
{ grep -hv '^#' "$tests/known" ${KNOWN:-}; sed '/^#/d; s/^/again /' "$tests/starts"; } | LC_ALL=C sort >"$known"
if [ $# = 0 ]; then
  in_shell nice -n 15 cargo build --release -j "$THREADS" -p nixeval >"$QUICK/build.txt" 2>&1 || { cat "$QUICK/build.txt"; exit 1; }
  bin=$CARGO_TARGET_DIR/release/nixeval
  part units bash -c unit_tests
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
part names "$tests/names.sh" "$bin"
part cells env SOME=yes "$(python_path)" "$tests/ahead/cells.py" "$bin"
# It compares times, so nothing else of this script may run beside it.
for job in "${jobs[@]}"; do tail --pid="$job" -f /dev/null; done
part ahead env SOME=yes WAYS=8 "$(python_path)" "$tests/ahead/table.py" check "$bin"
[ ${#jobs[@]} != 0 ] || { echo "there is no part $PARTS"; exit 2; }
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
