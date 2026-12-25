#!/usr/bin/env bash
# gate.sh [PART..]    all that has to be right before a merge, with one line for each part: STATE PART SECONDS DETAIL
#
#   good      the part has compared its results with those of Nix, and all are right or in the file `known`
#   BAD       it has not. $GATE/PART.txt has the output
#   info      numbers without a limit. They do not change the exit status
#   not run   it could not run, and DETAIL says why. That is not good: the exit status is 2. For BAD it is 1
#
# BIN=PROGRAM       test this program, without a build and without unit tests
# CHECKED=PROGRAM   a debug build for the part `checks`
# BEFORE=PROGRAM    the program without the change: `instructions` compares with it. MORE=0.5 is the limit in %
# SEED=N            the first random program. Without it, each commit has its own. PROGRAMS=20000 is for the part `threads`
# GATE=FOLDER       the output, default $OUT/gate
# The settings NIXEVAL_* go to the program. The parts with threads set their own ones. FIRST, NEXT and NEED are for `edits`.
set -u
. "$(dirname "$0")/lib.sh"
root=$(dirname "$tests")
export OUT=${OUT:-$root/.build} CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$root/target} THREADS=${THREADS:-6}
GATE=${GATE:-$OUT/gate}
SEED=${SEED:-$(git -C "$root" rev-list --count HEAD)}
rattle_bin=$OUT/nixeval_cli.o3
[ -z "${BIN:-}" ] || rattle_bin=$(full_path "$BIN")
rustc_bin=$CARGO_TARGET_DIR/release/nixeval
mkdir -p "$GATE"

parts=(build units quick quick-rustc library order one-thread four-threads eight-threads small-tasks collections slow nixpkgs hosts
  repeat-server repeat-nixpkgs instructions limits scopes growth items heap checks threads tables packages edits systems fuzz fuzz-state races)
# These run only if you name them.
others=(scaling)

not_run() { echo "$*"; exit 3; }
info() { echo "$*"; exit 4; }
quick() {
  local bad code
  QUICK=$GATE/$1 "$tests/quick.sh" "$2" | tee "$GATE/$1.lines"; code=${PIPESTATUS[0]}
  bad=$(awk '$2 == "BAD" {printf " %s", $1}' "$GATE/$1.lines")
  echo "$(cat "$GATE/$1"/*.states | wc -l) cases.${bad:+ BAD:$bad}"
  return "$code"
}
python() { "$(python_path)" "$@"; }

part_build() {
  [ -z "${BIN:-}" ] || not_run "BIN is given"
  (cd "$root" && tools/build.sh o3 nixeval_cli && nix develop "$root/.." -c cargo build --release -j "$THREADS") || return 1
  echo "rattle: $(stat -c %s "$rattle_bin") bytes, rustc: $(stat -c %s "$rustc_bin") bytes"
}
part_units() {
  [ -z "${BIN:-}" ] || not_run "BIN is given"
  local code
  PARTS="rust rattle" QUICK=$GATE/units "$tests/quick.sh" | tee "$GATE/units.lines"; code=${PIPESTATUS[0]}
  sed -nE 's/^(rust|rattle) +(good|BAD) +/\1: /p' "$GATE/units.lines" | paste -sd'; '
  return "$code"
}
part_quick() { quick quick "$rattle_bin"; }
part_quick-rustc() { [ -z "${BIN:-}" ] || not_run "BIN is given"; quick quick-rustc "$rustc_bin"; }
part_library() {
  [ -z "${BIN:-}" ] || not_run "BIN is given"
  (cd "$root" && tools/build.sh lib embed && nix develop "$root/.." -c cargo build --release -j "$THREADS" -p embed) || return 1
  local library bad=
  for library in "$OUT/embed.so" "$CARGO_TARGET_DIR/release/libnixcore.a"; do
    HOST=$GATE/library.${library##*.} "$tests/host/run.sh" "$library" || bad+=" $library"
  done
  echo "the library of rattle and of rustc in a program with the libraries of Nix${bad:+, BAD:$bad}"
  [ -z "$bad" ]
}
part_order() {
  # This option needs the order of one thread.
  grep '^plain' "$tests/ways/ways" >"$GATE/order.ways"
  WAYS=$GATE/order.ways OPTIONS="--check all" quick order "$rattle_bin"
}

# workload NAME COMMAND..
workload() {
  local name=$1; shift
  (cd "$tests/../../bench/workloads" && NIX_PATH=nixpkgs=$(nixpkgs_path) NIX_REMOTE=dummy:// "$@" --eval --strict --json "$name.nix")
}

# has_threads N    a suite with a setting that does nothing proves nothing
has_threads() {
  local counts=$GATE/threads.counts
  rm -f "$counts"
  NIXEVAL_WORKERS=$1 NIXEVAL_COUNTS=$counts workload nixos-server "$rattle_bin" >/dev/null
  [ "$(count tasks "$counts")" -gt 0 ] || not_run "NIXEVAL_WORKERS=$1 starts no task"
}
part_one-thread() { has_threads 2; NIXEVAL_WORKERS=1 quick one-thread "$rattle_bin"; }
part_four-threads() { has_threads 4; NIXEVAL_WORKERS=4 quick four-threads "$rattle_bin"; }
part_eight-threads() { has_threads 8; NIXEVAL_WORKERS=8 quick eight-threads "$rattle_bin"; }
part_small-tasks() { has_threads 8; NIXEVAL_WORKERS=8 NIXEVAL_START=0 NIXEVAL_BATCH=1 quick small-tasks "$rattle_bin"; }

# A collection at each safe point, and with threads at each third one. An evaluation with collections can start again where one
# without them does not, so `again` is good here.
part_collections() {
  export SLOWER=4
  NIXEVAL_WORKERS=1 NIXEVAL_COLLECT_STRESS=1 quick collections-1 "$rattle_bin"
  NIXEVAL_WORKERS=8 NIXEVAL_START=0 NIXEVAL_BATCH=1 NIXEVAL_COLLECT_STRESS=3 quick collections-8 "$rattle_bin"
  local folder part bad=
  for folder in "$GATE"/collections-{1,8}; do
    for part in $(awk '$2 == "BAD" {print $1}' "$folder.lines"); do
      [ -s "$folder/$part.new" ] && ! grep -v '^again ' "$folder/$part.new" || bad+=" $part"
    done
  done
  echo "$(cat "$GATE"/collections-{1,8}/*.states | wc -l) cases.${bad:+ BAD:$bad}"
  [ -z "$bad" ]
}

# All ways and all programs, against the file `known`
part_slow() {
  local bad
  STATES=$GATE/slow.states SLOW=1 "$tests/ways/run.sh" check "$rattle_bin"
  [ $? -le 1 ] || return 1
  bad=$(grep -v '^ok ' "$GATE/slow.states" | sort | comm -23 - <({ cat "$tests/known"; sed 's/^/again /' "$tests/starts"; } | sort))
  echo "$(wc -l <"$GATE/slow.states") runs, not known: ${bad:-none}" | tr '\n' ' '
  [ -z "$bad" ]
}

# with_threads COMMAND..    with 1, 2, 4, 8 and 16 threads. With 2, the main thread does most of the work
with_threads() {
  local count bad=
  for count in 1 2 4 8 16; do
    NIXEVAL_WORKERS=$count "$@" || bad+=" $count"
  done
  echo "with 1, 2, 4, 8 and 16 threads${bad:+, BAD with$bad}"
  [ -z "$bad" ]
}
part_nixpkgs() { with_threads "$tests/nixpkgs.sh" all "$rattle_bin"; }
part_hosts() {
  [ -s "${TARGETS:-$RATTLE_HOME/targets}/hosts.list" ] || not_run "there are no private flakes"
  with_threads "$tests/hosts.sh" "$rattle_bin"
}

# repeat TIMES COMMAND..    each run writes one state
repeat() {
  local times=$1 i; shift
  : >"$GATE/repeat"
  for ((i = 0; i < times; i++)); do STATES=$GATE/repeat.one "$@"; cat "$GATE/repeat.one" >>"$GATE/repeat"; done
  echo "$times runs with $NIXEVAL_WORKERS threads: $(summary "$GATE/repeat")"
  [ "$(grep -c '^ok ' "$GATE/repeat")" = "$times" ]
}
part_repeat-server() { has_threads 16; NIXEVAL_WORKERS=16 repeat 100 "$tests/workloads.sh" "$rattle_bin" nixos-server; }
part_repeat-nixpkgs() { has_threads 16; NIXEVAL_WORKERS=16 repeat 10 "$tests/nixpkgs.sh" all "$rattle_bin"; }

# instructions BIN WORKLOAD    the smallest number of 5 runs, with one thread
instructions() {
  for _ in 1 2 3 4 5; do
    NIXEVAL_WORKERS=1 workload "$2" "$(perf_path)" stat -x, -e instructions:u "$1" 2>&1 >/dev/null | awk -F, '/instructions/ {print $1}'
  done | sort -n | head -1
}
part_instructions() {
  [ -n "${BEFORE:-}" ] || not_run "BEFORE is not given"
  local name old new worst=0 change
  for name in nixpkgs-hello nixos-server nixos-plasma synthetic/{attrs,calls,derivations,strings}; do
    old=$(instructions "$(full_path "$BEFORE")" "$name") new=$(instructions "$rattle_bin" "$name")
    [ -n "$old" ] && [ -n "$new" ] || { echo "$name has no number"; return 1; }
    change=$(awk -v old="$old" -v new="$new" 'BEGIN {printf "%.2f", (new / old - 1) * 100}')
    echo "$name: $old $new $change %"
    worst=$(printf '%s\n' "$worst" "$change" | sort -g | tail -1)
  done
  echo "one thread: at most $worst % more instructions, the limit is ${MORE:-0.5} %"
  awk -v worst="$worst" -v limit="${MORE:-0.5}" 'BEGIN {exit worst > limit}'
}

# Full areas of memory, and a system that gives no threads
part_limits() {
  "$root/crates/eval/limits.sh" "$rattle_bin" >"$GATE/limits.lines"; local code=$?
  cat "$GATE/limits.lines"
  echo "$(grep -c ': same$' "$GATE/limits.lines") of $(wc -l <"$GATE/limits.lines") lines are the same"
  return $code
}

part_scopes() { python "$tests/random/programs.py" "$SEED" 3000 "$rattle_bin" "$rattle_bin:all"; }
part_growth() { python "$tests/random/growth.py" "$SEED" 1000 "$rattle_bin"; }
part_items() { python "$tests/random/items.py" "$SEED" 3000 "$rattle_bin"; }
part_heap() { python "$tests/random/heap.py" "$SEED" 3000 "$rattle_bin"; }
# A debug build checks each word of the heap and of the tables after a collection. It is slow.
part_checks() {
  local program=${CHECKED:-}
  if [ -z "$program" ]; then
    [ -z "${BIN:-}" ] || not_run "BIN is given, and CHECKED is not"
    (cd "$root" && nix develop "$root/.." -c cargo build -j "$THREADS") || return 1
    program=$CARGO_TARGET_DIR/debug/nixeval
  fi
  LIMIT=${LIMIT:-120} python "$tests/random/heap.py" "$SEED" 300 "$(full_path "$program")"
}
part_threads() { python "$tests/random/threads.py" "$SEED" "${PROGRAMS:-20000}" "$rattle_bin"; }
part_tables() { python "$tests/random/tables.py" "$SEED" 1000 "$rattle_bin"; }
part_packages() { python "$tests/random/packages.py" "$SEED" 200 "$rattle_bin"; }
part_edits() { python "$tests/random/edits.py" "$SEED" 800 "$rattle_bin"; }
part_systems() { python "$tests/random/edits.py" nixos "$SEED" 80 "$rattle_bin"; }
part_fuzz() { "$tests/fuzz/run.sh" hunt "$SEED" 20000; }
part_fuzz-state() { STATE=1 "$tests/fuzz/run.sh" hunt "$SEED" 20000; }
part_races() { "$tests/sanitize.sh" thread; }

# The time against the number of threads
part_scaling() {
  QUICK=yes "$tests/scaling.sh" "$rattle_bin" 2>&1 | tee "$GATE/scaling.lines"
  [ "${PIPESTATUS[0]}" = 0 ] || not_run "scaling.sh fails: $(tail -1 "$GATE/scaling.lines")"
  info "$(tail -1 "$GATE/scaling.lines")"
}

[ $# != 0 ] || set -- "${parts[@]}"
for name; do
  [[ " ${parts[*]} ${others[*]} " = *" $name "* ]] || { echo "there is no part $name. The parts: ${parts[*]} ${others[*]}"; exit 2; }
done
status=0
for name; do
  start=$SECONDS
  (ulimit -c 0; "part_$name") >"$GATE/$name.txt" 2>&1
  case $? in
    0) state=good ;;
    4) state=info ;;
    3) state="not run"; [ $status != 0 ] || status=2 ;;
    *) state=BAD; status=1 ;;
  esac
  printf '%-8s %-15s %4d s  %s\n' "$state" "$name" $((SECONDS - start)) "$(tail -1 "$GATE/$name.txt" | cut -c1-180)"
done
exit $status
