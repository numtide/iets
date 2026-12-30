#!/usr/bin/env bash
# platform.sh [PART..]    the tests for a new computer or a new system. They need only a Nix, a network and this repository
# The compiler, the tools, Nixpkgs and the Nix to compare with come from platform/tools.nix, for the system of this computer.
#
#   build     the program and the library
#   units     the unit tests of all crates
#   record    asks this Nix for all recorded results again, and the next parts use them. The names of those that differ have to be
#             the ones in platform/SYSTEM
#   one       `quick.sh` with one thread
#   eight     `quick.sh` with 8 threads
#   small     the same, but the helpers start at the first cell, and each cell is a task
#   system    hello, two NixOS systems and one name of 20 in nixpkgs, all for this system and not for x86-64
#   random    random programs with one thread and with 8, against Nix
#
# OUT=FOLDER     all files, default .build/platform. A part uses what earlier ones left there
# BIN=PROGRAM    tests this program, without a build
# HERE=yes       takes the tools from PATH, and NIXPKGS, NIX_ORACLE and NIX_SRC from the variables
# JOBS, THREADS  how many programs run at the same time, and how many compilers
# SLOWER=20      longer limits of time, for an emulator. A busy computer needs 4. COUNT=300 is the number of random programs for each tool
# The settings of quick.sh go to it: PARTS="semantics cli" runs only these suites.
set -u
tests=$(cd "$(dirname "$0")" && pwd)
root=$(dirname "$tests")
OUT=${OUT:-$root/.build/platform}
mkdir -p "$OUT"
OUT=$(cd "$OUT" && pwd)
export OUT

# The bash of macOS is old. It has to read only this.
if [ -z "${HERE:-}" ]; then
  for name in nix source bash; do nix-build "$tests/platform/tools.nix" -A $name -o "$OUT/$name" >/dev/null || exit 2; done
  NIXPKGS=$(nix-instantiate --eval "$tests/platform/tools.nix" -A nixpkgs | tr -d '"')
  export NIXPKGS HERE=yes NIX_BUILD_SHELL=$OUT/bash/bin/bash NIX_ORACLE=$OUT/nix/bin/nix-instantiate NIX_SRC=$OUT/source
  exec "$OUT/nix/bin/nix-shell" "$tests/platform/tools.nix" -A shell --run "$(printf '%q ' "$NIX_BUILD_SHELL" "$tests/platform.sh" "$@")"
fi

export REFS=${REFS:-$OUT/refs} CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$OUT/target} THREADS=${THREADS:-6} SLOWER=${SLOWER:-1}
NIX_SRC=$(readlink -f "$NIX_SRC")
. "$tests/lib.sh"
needs NIXPKGS
system=$("$NIX_ORACLE" --eval --raw -E builtins.currentSystem)
# In a new folder, `readlink` would give nothing for a program that is not built yet.
[ -n "${BIN:-}" ] || mkdir -p "$CARGO_TARGET_DIR/release"
bin=$(readlink -f "${BIN:-$CARGO_TARGET_DIR/release/nixeval}")
copy=$OUT/copy

part_build() { cd "$root" && cargo build --release -j "$THREADS"; }
part_units() {
  local code
  cd "$root" || return
  cargo test --no-fail-fast -j "$THREADS" >"$OUT/units.lines" 2>&1; code=$?
  cat "$OUT/units.lines"
  awk '/^test result/ {good += $4; bad += $6} END {print good + 0 " passed, " bad + 0 " failed"}' "$OUT/units.lines"
  return $code
}

# The recorded results are beside the tests, so a copy of both gets those of this system.
new_copy() {
  rm -rf "$copy"
  mkdir -p "$copy/evaluator/crates/eval/src" "$copy/bench"
  cp -R "$tests" "$copy/evaluator/tests"
  cp -R "$root/crates/eval/src/cases" "$copy/evaluator/crates/eval/src/cases"
  cp -R "$root/../bench/workloads" "$copy/bench/workloads"
  cp -R "$root/../tests" "$copy/tests"
  chmod -R u+w "$copy"
}
needs_copy() { [ -e "$OUT/recorded" ] || not_run "the part record has to come first"; }
not_run() { echo "$*"; exit 3; }

record() {
  # A limit that ends Nix would become its recorded result.
  export SLOWER=$((4 * SLOWER))
  cd "$copy/evaluator/tests" || return
  case $1 in
    semantics | ways) "./$1/run.sh" record "$NIX_ORACLE" ;;
    # The peak of the memory is another one each time.
    garbage) ./garbage/run.sh record "$NIX_ORACLE" ;;
    cli | review) "./$1/run.sh" record "$NIX_ORACLE" ;;
    caches) CASES=caches ./review/run.sh record "$NIX_ORACLE" ;;
    workloads) ./workloads.sh record "$NIX_ORACLE" ;;
    builtins)
      cd ../crates/eval/src/cases &&
        grep -l '^> ' *.txt | grep -v '^\(front\|traces\)\.' | xargs -P "$JOBS" -L 1 ./run.sh record "$NIX_ORACLE" ;;
  esac
}
export -f record not_run
# The cases whose results in the copy are not those of the repository. A result with many cases gives one line for each.
changed() {
  local file name
  cd "$copy/evaluator" || return
  for file in tests/{semantics,ways,garbage}/*.exp; do
    name=${file#tests/}
    cmp -s <(grep -av '^~' "$file") <(grep -av '^~' "$root/$file") || echo "${name%.exp}"
  done
  for file in tests/{cli,review,caches}/results tests/workloads/results crates/eval/src/cases/*.txt; do
    diff <(awk -v name="$file" "$one_line" "$root/$file") <(awk -v name="$file" "$one_line" "$file") | sed -n 's/^> //p' | cut -f1
  done
}
one_line='
  /^[$>] / || name ~ /workloads/ {if (n++) print text; text = (name ~ /workloads/ ? $1 : name " " $0) "\t"}
  {gsub(/\t/, " "); text = text " " $0}
  END {print text}'
# Only on x86-64, Nix finds that its stack is full. On ARM, a signal ends it. The error of x86-64 stays the right result.
keep_ends() {
  local file
  cd "$copy/evaluator/tests" || return
  for file in {semantics,ways,garbage}/*.exp; do
    if [ "$(tail -1 "$file")" = "= 139" ] && [ "$(tail -1 "$tests/$file")" != "= 139" ]; then
      echo "a signal ends Nix: $file"
      cp "$tests/$file" "$file"
    fi
  done
}
part_record() {
  local names=(semantics ways garbage cli review caches workloads builtins) name bad=0 expected=$tests/platform/$system
  export copy NIX_ORACLE JOBS
  rm -f "$OUT/recorded"
  new_copy
  printf '%s\n' "${names[@]}" | xargs -P "$JOBS" -I{} bash -c 'record "$1" >"$OUT/record.$1" 2>&1 || echo "{} fails: $(tail -1 "$OUT/record.$1")"' - {} | tee "$OUT/record.bad"
  [ ! -s "$OUT/record.bad" ] || return 1
  keep_ends
  changed | LC_ALL=C sort -u >"$OUT/changed"
  touch "$OUT/recorded"
  cat "$OUT/changed"
  diff <(cat "$expected" 2>/dev/null) "$OUT/changed" >"$OUT/changed.diff" || { echo "not as in platform/$system:"; cat "$OUT/changed.diff"; bad=1; }
  echo "$(wc -l <"$OUT/changed") results differ from those of x86_64-linux"
  return $bad
}

# quick NAME SETTING..
quick() {
  local name=$1 code; shift
  needs_copy
  env "$@" QUICK="$OUT/quick-$name" "$copy/evaluator/tests/quick.sh" "$bin" | tee "$OUT/$name.lines"; code=${PIPESTATUS[0]}
  echo "$(cat "$OUT/quick-$name"/*.states | wc -l) cases.$(awk '$2 != "good" && $2 != "s." && NF > 2 {printf " %s", $0}' "$OUT/$name.lines")"
  return "$code"
}
part_one() { quick one NIXEVAL_WORKERS=1; }
part_eight() { quick eight NIXEVAL_WORKERS=8; }
part_small() { quick small NIXEVAL_WORKERS=8 NIXEVAL_START=0 NIXEVAL_BATCH=1; }

part_system() {
  local name count bad=0 folder=$OUT/system
  mkdir -p "$folder"
  clean_env
  export NIX_REMOTE=dummy:// NIX_PATH=nixpkgs=$NIXPKGS
  evaluate() { timeout -s KILL $((300 * SLOWER)) "$@" --eval --readonly-mode --strict --json "$folder/$name.nix" 2>&1; }
  for name in nixpkgs-hello nixos-server nixos-plasma; do
    # There is no NixOS for macOS, but a Mac can evaluate one for Linux.
    sed "s/x86_64-linux/${system/darwin/linux}/g" "$root/../bench/workloads/$name.nix" >"$folder/$name.nix"
    evaluate "$NIX_ORACLE" >"$folder/$name.want"
    grep -q '^"/nix/store/.*\.drv"$' "$folder/$name.want" || { echo "Nix gives no path for $name"; bad=1; }
    for count in 1 8; do
      NIXEVAL_WORKERS=$count evaluate "$bin" >"$folder/$name.$count"
      if cmp -s "$folder/$name.want" "$folder/$name.$count"; then echo "ok $name $count"; else echo "value $name $count"; bad=1; fi
    done
  done
  SYSTEM=$system CHUNK=32 EVERY=20 STATES=$folder/states "$tests/nixpkgs.sh" "$bin" || bad=1
  return $bad
}

part_random() {
  local code=0 tool count
  export NIXEVAL_WORKERS=${NIXEVAL_WORKERS:-8}
  for tool in programs growth items regexes heap tables files threads; do
    echo "== $tool"
    # Few programs of these two give work to a helper.
    case $tool in items | threads) count=$((4 * ${COUNT:-300})) ;; *) count=${COUNT:-300} ;; esac
    python3 "$tests/random/$tool.py" "${SEED:-1}" "$count" "$bin" || { code=1; echo "BAD $tool"; }
  done | tee "$OUT/random.lines"
  echo "$(grep '^BAD' "$OUT/random.lines" | tr '\n' ' ')"
  ! grep -q '^BAD' "$OUT/random.lines"
}

parts=(build units record one eight small system random)
[ -z "${BIN:-}" ] || parts=("${parts[@]:2}")
[ $# = 0 ] || parts=("$@")
status=0
echo "$system, $("$NIX_ORACLE" --version)"
for name in "${parts[@]}"; do
  declare -F "part_$name" >/dev/null || { echo "there is no part $name"; exit 2; }
  start=$SECONDS
  (ulimit -c 0; "part_$name") >"$OUT/$name.txt" 2>&1
  case $? in 0) state=good ;; 3) state="not run"; [ $status != 0 ] || status=2 ;; *) state=BAD; status=1 ;; esac
  printf '%-8s %-8s %5d s  %s\n' "$state" "$name" $((SECONDS - start)) "$(tail -1 "$OUT/$name.txt" | cut -c1-300)"
done
exit $status
