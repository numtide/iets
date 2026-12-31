#!/usr/bin/env bash
# run.sh hunt SEED COUNT [FIRST]   compares COUNT random programs with Nix. A SEED always gives the same programs.
# run.sh text FILE..               compares the programs in files. The first byte is the format: s, l, j, x, n or y (oracle.cc).
# run.sh show SEED FIRST COUNT     prints programs
# JOBS=5   MODE=helpers|all   GROUP=1: programs for one evaluator   PLACES=1: also compare traces   BUILD=0: no build
# ROOM=16G: the memory for each of the JOBS   SLICE=NAME: the systemd slice for them
# DEPTH=1000: max-call-depth   STATE=1: programs that show what an operation evaluated (src/state.rs)
# $OUT/fuzz/report.txt gets each kind of difference with a small program. The exit code is not 0 if there is one.
set -euo pipefail
. "$(dirname "$0")/../lib.sh"
root=$(dirname "$tests")
export OUT=${OUT:-$root/.build} CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$root/target} THREADS=${THREADS:-5} JOBS=${JOBS:-5}
work=$OUT/fuzz
export ORACLE=$work/oracle BATCH=${BATCH:-$CARGO_TARGET_DIR/release/batch} DEPTH=${DEPTH:-1000}
mkdir -p "$work"
if [ "${BUILD:-1}" = 1 ]; then
  (cd "$root" && nix develop "$root/.." -c bash -c "cargo build -q -j $THREADS -p fuzz --bin fuzz && cargo build -q -j $THREADS -p fuzz --bin batch --release") >"$work/build.txt" 2>&1 ||
    { cat "$work/build.txt"; exit 1; }
  [ "$ORACLE" -nt "$tests/fuzz/oracle.cc" ] || "$tests/fuzz/oracle.sh" "$ORACLE"
fi

# A program can reach the parent folders, so they must be small.
place=$work/place/2/3/4/5/6
mkdir -p "$place" "$work/home"
cp -r "$tests/fuzz/files" "$place"
command=$1; shift
files=()
[ "$command" != text ] || for file; do files+=("$(realpath "$file")"); done
cd "$place/files"
clean_env
export HOME=$work/home
ulimit -c 0
ulimit -s 100000

# fuzz NAME ARG..    NAME is a folder for its files
fuzz() {
  local folder=$work/$1; shift
  mkdir -p "$folder"
  : >"$folder/report.txt"
  WORK=$folder REPORT=$folder/report.txt systemd-run --user --scope -q ${SLICE:+--slice="$SLICE"} \
    -p MemoryMax="${ROOM:-16G}" -p MemorySwapMax=0 -p OOMPolicy=continue nice -n 15 "$CARGO_TARGET_DIR/debug/fuzz" "$@"
}

case $command in
  show) fuzz show show "$@" ;;
  text) fuzz text text "${files[@]}" ;;
  hunt)
    seed=$1 count=$(($2 / JOBS)) first=${3:-0} code=0 reports=() sums=()
    for ((job = 0; job < JOBS; job++)); do
      reports+=("$work/job$job/report.txt") sums+=("$work/job$job.txt")
      fuzz "job$job" hunt "$seed" $((first + job * count)) "$count" >"$work/job$job.txt" 2>&1 &
    done
    for job in $(jobs -p); do wait "$job" || code=1; done
    cat "${reports[@]}" >"$work/report.txt"
    grep -h '^seed' "${sums[@]}"
    # The lines "COUNT KIND" of all jobs, added up.
    { grep -h '^  ' "${sums[@]}" || true; } | awk '{n = $1; $1 = ""; sum[$0] += n} END {for (kind in sum) printf "%5d %s\n", sum[kind], kind}' | sort -rn
    # A job that ends early has compared only a part.
    ran=$(grep -h '^seed' "${sums[@]}" | awk '{sum += $4 + $6 + $8} END {print sum + 0}')
    echo "$ran of $((count * JOBS)) programs ran, $(grep -h '^seed' "${sums[@]}" | awk '{sum += $(NF - 1)} END {print sum + 0}') different"
    [ "$ran" = $((count * JOBS)) ] && [ "$ran" -gt 0 ] || code=2
    exit $code ;;
esac
