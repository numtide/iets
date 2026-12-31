#!/usr/bin/env bash
# gate.sh [PART..]    all that has to be right before a merge, with one line for each part: STATE PART SECONDS DETAIL
#
#   good      the part has compared its results with those of Nix, and all are right or in the file `known`
#   BAD       it has not. $GATE/PART.txt has the output
#   info      numbers without a limit. They do not change the exit status
#   not run   it could not run, and DETAIL says why. That is not good: the exit status is 2. For BAD it is 1
#
# BIN=PROGRAM       test this program, without a build and without unit tests. LIBRARY=libnixcore.a is the same for the library
# CHECKED=PROGRAM   a debug build for the part `checks`
# PACKAGE=FOLDER    a Nix with this evaluator, for the parts `access` and `package`. NIX_EVAL_JOBS is for `package`, with the same libraries
# CHECKED_PACKAGE=FOLDER   the same with a debug build of the library: `package` looks with it for a wrong assertion
# BEFORE=PROGRAM    the program without the change: `instructions` compares with it, too. MORE=0.5 is the limit in %
# SEED=N            the first random program. Without it, each commit has its own. PROGRAMS=20000 is for the part `threads`
# GATE=FOLDER       the output, default $OUT/gate
# The settings NIXEVAL_* go to the program. The parts with threads set their own ones. FIRST, NEXT and NEED are for `edits`.
set -u
. "$(dirname "$0")/lib.sh"
root=$(dirname "$tests")
export OUT=${OUT:-$root/.build} CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$root/target} THREADS=${THREADS:-6}
GATE=${GATE:-$OUT/gate}
SEED=${SEED:-$(git -C "$root" rev-list --count HEAD)}
bin=$CARGO_TARGET_DIR/release/nixeval
[ -z "${BIN:-}" ] || bin=$(full_path "$BIN")
library=${LIBRARY:-$CARGO_TARGET_DIR/release/libnixcore.a}
mkdir -p "$GATE"

parts=(build units quick library one-processor old-processor order one-thread four-threads eight-threads small-tasks collections slow nixpkgs hosts
  repeat-server repeat-nixpkgs instructions limits scopes growth items heap checks threads tables packages edits systems ahead front fuzz fuzz-state images
  files races miri faults access package)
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
in_shell() { (cd "$root" && nix develop "$root/.." -c "$@"); }
build_library() {
  [ -z "${LIBRARY:-}" ] || return 0
  [ -z "${BIN:-}" ] || not_run "BIN is given, and LIBRARY is not"
  in_shell cargo build --release -j "$THREADS" -p embed || exit 1
}

part_build() {
  [ -z "${BIN:-}" ] || not_run "BIN is given"
  in_shell cargo build --release -j "$THREADS" || return 1
  echo "the program: $(stat -c %s "$bin") bytes, the library: $(stat -c %s "$library") bytes"
}
part_units() {
  [ -z "${BIN:-}" ] || not_run "BIN is given"
  PARTS=units QUICK=$GATE/units "$tests/quick.sh" | grep '^units'
  return "${PIPESTATUS[0]}"
}
part_quick() { quick quick "$bin"; }
# in_nix NAME    the library in a program with the libraries of Nix
in_nix() {
  build_library
  HOST=$GATE/$1 "$tests/host/run.sh" "$library" | tee "$GATE/$1.lines"; local code=${PIPESTATUS[0]}
  echo "$(grep -c ' good ' "$GATE/$1.lines") parts are good.$(awk '$2 == "BAD" {printf " BAD: %s", $1}' "$GATE/$1.lines")"
  return "$code"
}
part_library() { in_nix library; }
part_one-processor() { ONE_PROCESSOR=yes in_nix one-processor; }
# The form of the program and of the library for processors without AVX2
part_old-processor() {
  [ "$(uname -m)" = x86_64 ] || not_run "only for x86-64"
  local folder=$GATE/old
  CARGO_TARGET_DIR=$folder in_shell cargo build --release -j "$THREADS" -p nixeval -p embed \
    --config "target.'cfg(target_arch = \"x86_64\")'.rustflags=[\"-Ctarget-cpu=x86-64-v2\"]" || return 1
  HOST=$GATE/old-host OLD=yes "$tests/host/run.sh" "$folder/release/libnixcore.a" processors || return 1
  quick old-processor "$folder/release/nixeval"
}
part_order() {
  # This option needs the order of one thread. So no helper works, and `ahead` and `cells` prove nothing.
  local suites="semantics lang-nix lang-iets cli builtins review caches ways garbage edits workloads nixpkgs"
  grep '^plain' "$tests/ways/ways" >"$GATE/order.ways"
  PARTS=$suites WAYS=$GATE/order.ways OPTIONS="--check all" quick order "$bin"
}

# workload NAME COMMAND..
workload() {
  local name=$1; shift
  (cd "$tests/../../bench/workloads" && NIX_PATH=nixpkgs=$NIXPKGS NIX_REMOTE=dummy:// "$@" --eval --strict --json "$name.nix")
}

# has_threads N    a suite with a setting that does nothing proves nothing
has_threads() {
  needs NIXPKGS
  local counts=$GATE/threads.counts
  rm -f "$counts"
  NIXEVAL_WORKERS=$1 NIXEVAL_COUNTS=$counts workload nixos-server "$bin" >/dev/null
  [ "$(count tasks "$counts")" -gt 0 ] || not_run "NIXEVAL_WORKERS=$1 starts no task"
}
part_one-thread() { has_threads 2; NIXEVAL_WORKERS=1 quick one-thread "$bin"; }
part_four-threads() { has_threads 4; NIXEVAL_WORKERS=4 quick four-threads "$bin"; }
part_eight-threads() { has_threads 8; NIXEVAL_WORKERS=8 quick eight-threads "$bin"; }
part_small-tasks() { has_threads 8; NIXEVAL_WORKERS=8 NIXEVAL_START=0 NIXEVAL_BATCH=1 quick small-tasks "$bin"; }

# A collection at each safe point, and with threads at each third one. An evaluation with collections can start again where one
# without them does not, so `again` is good here.
part_collections() {
  export SLOWER=4
  NIXEVAL_WORKERS=1 NIXEVAL_COLLECT_STRESS=1 quick collections-1 "$bin"
  NIXEVAL_WORKERS=8 NIXEVAL_START=0 NIXEVAL_BATCH=1 NIXEVAL_COLLECT_STRESS=3 quick collections-8 "$bin"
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
  STATES=$GATE/slow.states SLOW=1 "$tests/ways/run.sh" check "$bin"
  [ $? -le 1 ] || return 1
  bad=$(grep -vE '^(ok|order) ' "$GATE/slow.states" | sort | comm -23 - <({ cat "$tests/known"; sed 's/^/again /' "$tests/starts"; } | sort))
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
part_nixpkgs() { needs NIXPKGS REFS; with_threads "$tests/nixpkgs.sh" all "$bin"; }
part_hosts() {
  needs TARGETS
  [ -s "$TARGETS/hosts.list" ] || not_run "there are no private flakes"
  with_threads "$tests/hosts.sh" "$bin"
}

# repeat TIMES COMMAND..    each run writes one state
repeat() {
  local times=$1 i; shift
  : >"$GATE/repeat"
  for ((i = 0; i < times; i++)); do STATES=$GATE/repeat.one "$@"; cat "$GATE/repeat.one" >>"$GATE/repeat"; done
  echo "$times runs with $NIXEVAL_WORKERS threads: $(summary "$GATE/repeat")"
  [ "$(grep -c '^ok ' "$GATE/repeat")" = "$times" ]
}
part_repeat-server() { has_threads 16; NIXEVAL_WORKERS=16 repeat 100 "$tests/workloads.sh" "$bin" nixos-server; }
part_repeat-nixpkgs() { needs REFS; has_threads 16; NIXEVAL_WORKERS=16 repeat 10 "$tests/nixpkgs.sh" all "$bin"; }

# instructions BIN WORKLOAD    the smallest number of 5 runs, with one thread and a cache of checked files
instructions() {
  for _ in 1 2 3 4 5; do
    NIXEVAL_WORKERS=1 XDG_CACHE_HOME=$GATE/cache workload "$2" "$PERF" stat -x, -e instructions:u "$1" 2>&1 >/dev/null |
      awk -F, '/instructions/ {print $1}'
  done | sort -n | head -1
}
# Compares with the numbers in instructions.txt, and with those of BEFORE. RECORD=yes writes the file.
part_instructions() {
  local name new old worst=0 change numbers=$tests/instructions.txt from
  needs NIXPKGS PERF
  mkdir -p "$GATE/cache"
  : >"$GATE/instructions.new"
  for name in nixpkgs-hello nixos-server nixos-plasma synthetic/{attrs,calls,derivations,strings}; do
    new=$(instructions "$bin" "$name")
    [ -n "$new" ] || { echo "$name has no number"; return 1; }
    echo "$name $new" >>"$GATE/instructions.new"
    for from in "$numbers" ${BEFORE:+"$BEFORE"}; do
      if [ "$from" = "$numbers" ]; then old=$(awk -v name="$name" '$1 == name {print $2}' "$numbers")
      else old=$(instructions "$(full_path "$from")" "$name"); fi
      [ -n "$old" ] || { echo "$name has no number in $from"; [ "${RECORD:-}" = yes ] && continue || return 1; }
      change=$(awk -v old="$old" -v new="$new" 'BEGIN {printf "%.2f", (new / old - 1) * 100}')
      echo "$name: $old $new $change %, against $(basename "$from")"
      worst=$(printf '%s\n' "$worst" "$change" | sort -g | tail -1)
    done
  done
  if [ "${RECORD:-}" = yes ]; then
    { grep '^#' "$numbers"; cat "$GATE/instructions.new"; } >"$GATE/instructions.recorded"
    cp "$GATE/instructions.recorded" "$numbers"
    worst=0
  fi
  echo "one thread: at most $worst % more instructions, the limit is ${MORE:-0.5} %"
  awk -v worst="$worst" -v limit="${MORE:-0.5}" 'BEGIN {exit worst > limit}'
}

# Full areas of memory, and a system that gives no threads
part_limits() {
  "$tests/limits.sh" "$bin" >"$GATE/limits.lines"; local code=$?
  cat "$GATE/limits.lines"
  echo "$(grep -c ': same$' "$GATE/limits.lines") of $(wc -l <"$GATE/limits.lines") lines are the same"
  return $code
}

part_scopes() { python "$tests/random/programs.py" "$SEED" 3000 "$bin" "$bin:all"; }
part_growth() { python "$tests/random/growth.py" "$SEED" 1000 "$bin"; }
part_items() {
  local code=0
  python "$tests/random/items.py" "$SEED" 3000 "$bin" || code=$?
  python "$tests/random/messages.py" "$SEED" 2000 "$bin" || code=$?
  LIMIT=${LIMIT:-10} python "$tests/random/regexes.py" "$SEED" 600 "$bin" || code=$?
  return $code
}
part_heap() { python "$tests/random/heap.py" "$SEED" 3000 "$bin"; }
# A debug build checks each word of the heap and of the tables after a collection. It is slow.
part_checks() {
  local program=${CHECKED:-}
  if [ -z "$program" ]; then
    [ -z "${BIN:-}" ] || not_run "BIN is given, and CHECKED is not"
    in_shell cargo build -j "$THREADS" || return 1
    program=$CARGO_TARGET_DIR/debug/nixeval
  fi
  LIMIT=${LIMIT:-120} python "$tests/random/heap.py" "$SEED" 300 "$(full_path "$program")"
}
part_threads() { python "$tests/random/threads.py" "$SEED" "${PROGRAMS:-20000}" "$bin"; }
part_tables() { python "$tests/random/tables.py" "$SEED" 1000 "$bin"; }
part_packages() { python "$tests/random/packages.py" "$SEED" 200 "$bin"; }
part_edits() { python "$tests/random/edits.py" "$SEED" 800 "$bin"; }
part_systems() { python "$tests/random/edits.py" nixos "$SEED" 80 "$bin"; }
part_ahead() {
  needs NIXPKGS
  local code=0
  python "$tests/ahead/table.py" check "$bin" || code=1
  python "$tests/ahead/table.py" calls "$bin" || code=1
  python "$tests/ahead/cells.py" "$bin" || code=1
  return $code
}
# The parser and the checks against `nix-instantiate --parse`, and the parts of the front end against each other
part_front() {
  in_shell cargo build -q --release -j "$THREADS" -p frontprobe || return 1
  "$tests/front/front.sh" "$CARGO_TARGET_DIR/release/frontprobe" check "$SEED"
}
part_fuzz() { "$tests/fuzz/run.sh" hunt "$SEED" 20000; }
# Changed images of compiled code, with right hashes: no access to a wrong address
part_images() {
  local code=0 way folder=$GATE/images
  in_shell cargo build -q -j "$THREADS" -p fuzz --bin images && in_shell cargo build -q -j "$THREADS" -p fuzz --bin images --release || return 1
  for way in "0 debug" "0 release" "1 release"; do
    rm -rf "$folder"
    STRESS=${way% *} "$CARGO_TARGET_DIR/${way#* }/images" "$folder" "$SEED" 10000 "$tests/fuzz/files/image.nix" || code=1
  done
  return $code
}
part_fuzz-state() { STATE=1 "$tests/fuzz/run.sh" hunt "$SEED" 20000; }
# Damaged JSON, TOML, source and lock files, with the assertions of a debug build
part_files() {
  in_shell cargo build -q -j "$THREADS" -p nixeval && python "$tests/random/files.py" "$SEED" 20000 "$CARGO_TARGET_DIR/debug/nixeval"
}
part_races() { "$tests/sanitize.sh" thread; }
part_miri() { "$tests/sanitize.sh" miri && "$tests/sanitize.sh" order; }
# Whether the tests find faults on purpose
part_faults() { python "$tests/faults/run.py"; }
# What Nix with this evaluator can read and start. PACKAGE is the folder of that Nix.
part_access() {
  [ -n "${PACKAGE:-}" ] || not_run "PACKAGE=FOLDER is missing: a Nix with this evaluator"
  ACCESS=$GATE/access "$tests/access/run.sh" "$PACKAGE"
}
# Commands of Nix that ask for a text, or for one attribute. The last three collect at each safe point.
part_package() {
  [ -n "${PACKAGE:-}" ] || not_run "PACKAGE=FOLDER is missing: a Nix with this evaluator"
  local code=0
  python "$tests/package/texts.py" "$PACKAGE" || code=1
  python "$tests/package/values.py" sets 2000 "$SEED" "$PACKAGE" || code=1
  python "$tests/package/values.py" json 4000 "$SEED" "$PACKAGE" || code=1
  CACHE=full _NIX_EVAL_CORE_STRESS=1 python "$tests/package/values.py" json 1000 "$SEED" "$PACKAGE" || code=1
  python "$tests/package/together.py" "$PACKAGE" || code=1
  python "$tests/package/mixed.py" "$SEED" 1000 "$PACKAGE" || code=1
  python "$tests/package/orders.py" "$PACKAGE" || code=1
  python "$tests/package/soon.py" "$PACKAGE" || code=1
  python "$tests/package/expected.py" "$SEED" 60 "$PACKAGE" || code=1
  python "$tests/package/asked.py" "$PACKAGE" || code=1
  python "$tests/package/outside.py" "$PACKAGE" || code=1
  python "$tests/package/links.py" "$PACKAGE" || code=1
  python "$tests/package/images.py" "$PACKAGE" || code=1
  python "$tests/package/settings.py" "$SEED" 1000 "$PACKAGE" || code=1
  python "$tests/package/names.py" "$PACKAGE" || code=1
  python "$tests/package/starts.py" "$PACKAGE" || code=1
  python "$tests/package/memory.py" "$PACKAGE" || code=1
  if [ -n "${CHECKED_PACKAGE:-}" ]; then
    python "$tests/package/mixed.py" "$SEED" 300 "$CHECKED_PACKAGE" || code=1
    python "$tests/package/orders.py" "$CHECKED_PACKAGE" answers printed results || code=1
  fi
  return $code
}

# The time against the number of threads
part_scaling() {
  needs BASELINE NIXPKGS PERF REFS
  QUICK=yes "$tests/scaling.sh" "$bin" 2>&1 | tee "$GATE/scaling.lines"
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
