#!/usr/bin/env bash
# bench.sh BIN [WORKLOAD..]    BIN against $BASELINE on ../../bench/workloads: instructions, cycles, wall time, peak RSS
# The runs alternate, and the order in a pair changes each round. BASELINE can be another build of this evaluator.
# ROUNDS=10  CPU=2  FOREIGN=5: cycles and time come only from pairs in which other programs used at most 5 % of the core.
# CHECK=cached lets this evaluator skip the check of store files that an earlier run checked: a warm cache after one run.
# FILES=yes lets iets keep its compiled files in the same way. wall.py measures with more than one core.
#
# Compare instructions first. The place of the code alone changes the cycles of a build by 4 to 5 %.
set -u
. "$(dirname "$0")/lib.sh"
new=$(full_path "$1"); shift
old=$(full_path "$BASELINE")
clean_env
ROUNDS=${ROUNDS:-10} CPU=${CPU:-2} FOREIGN=${FOREIGN:-5}
[ $# = 0 ] && set -- nixpkgs-hello nixos-minimal nixos-server nixos-plasma
perf=$(perf_path)
cd "$tests/../../bench/workloads"
NIXPKGS=$(nixpkgs_path)
export NIXPKGS NIX_PATH=nixpkgs=$NIXPKGS NIX_REMOTE=dummy://
siblings=$(cat "/sys/devices/system/cpu/cpu$CPU/topology/thread_siblings_list")
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
exec 9>"${TMPDIR:-/tmp}/nixeval-bench.lock"
flock -n 9 || { echo "another benchmark runs" >&2; flock 9; }

# The tracing cache of iets would skip the work.
arguments() {
  case $(basename "$1") in
    iets*) echo eval --impure --workers 1 $([ -n "${FILES:-}" ] && echo "--no-tracing-cache --cache-dir $work/files" || echo --no-cache) ;;
    *) echo --eval --readonly-mode --check "${CHECK:-helpers}" ;;
  esac
}

# Clock ticks that all programs used on the core.
busy() { awk -v cpus="$siblings" 'BEGIN {n = split(cpus, c, "[,-]"); for (i = 1; i <= n; i++) want["cpu" c[i]] = 1}
  $1 in want {sum += $2 + $3 + $4 + $7 + $8} END {print sum}' /proc/stat; }

# run BIN WORKLOAD    prints: instructions cycles milliseconds KiB foreign-percent
run() {
  local before after
  before=$(busy)
  "$perf" stat -o "$work/counts" -e instructions:u,cycles:u -- \
    taskset -c "$CPU" time -o "$work/rss" -f %M "$1" $(arguments "$1") "$2.nix" >"$work/out" 2>"$work/err" ||
    { cat "$work/err" >&2; exit 1; }
  after=$(busy)
  awk -v ticks=$((after - before)) -v rss="$(tail -1 "$work/rss")" '
    {gsub(",", "")}
    /instructions:u/ {ins = $1}
    /cycles:u/ {cyc = $1}
    /elapsed/ {wall = $1}
    /seconds (user|sys)/ {own += $1}
    END {
      other = ticks / 100 - own; if (other < 0.015) other = 0
      printf "%.0f %.0f %.2f %d %.1f\n", ins, cyc, wall * 1000, rss, 100 * other / wall
    }' "$work/counts"
}

measure() {
  local name=$1 round order
  for side in old new; do run "${!side}" "$name" >/dev/null; mv "$work/out" "$work/out.$side"; done
  cmp -s "$work/out.old" "$work/out.new" || echo "$name: the results differ: $(cat "$work/out.old" "$work/out.new" | tr '\n' ' ')"
  : >"$work/all"
  for round in $(seq "$ROUNDS"); do
    [ $((round % 2)) = 0 ] && order="old new" || order="new old"
    for side in $order; do run "${!side}" "$name" >"$work/$side"; done
    cat "$work/old" "$work/new" | tr '\n' ' ' >>"$work/all"; echo >>"$work/all"
  done
  awk -v limit="$FOREIGN" '$5 <= limit && $10 <= limit' "$work/all" >"$work/quiet"
  report "$name"
}

# The ratio is the median of the ratios of all pairs.
report() {
  local kept column pairs label scale unit
  kept=$(wc -l <"$work/quiet")
  while read -r column pairs label scale unit; do
    [ -s "$work/$pairs" ] || continue
    awk -v c="$column" -v s="$scale" '{print $c / s, $(c + 5) / s, $(c + 5) / $c}' "$work/$pairs" >"$work/column"
    printf '%-24s %-13s %10.1f %10.1f %-2s  %.3f  (%.3f - %.3f)\n' "$1" "$label" "$(median 1)" "$(median 2)" "$unit" "$(median 3)" \
      "$(cut -d' ' -f3 "$work/column" | sort -g | head -1)" "$(cut -d' ' -f3 "$work/column" | sort -g | tail -1)"
  done <<<'1 all instructions 1e6 M
2 quiet cycles 1e6 M
3 quiet wall 1 ms
4 all peak-rss 976.5625 MB'
  [ "$kept" = "$ROUNDS" ] || echo "  $((ROUNDS - kept)) of $ROUNDS pairs had foreign load"
}
median() { cut -d' ' -f"$1" "$work/column" | sort -g | awk '{v[NR] = $1} END {print (v[int((NR + 1) / 2)] + v[int(NR / 2) + 1]) / 2}'; }

echo "old: $old"
echo "new: $new"
printf '%-24s %-13s %10s %10s %-2s  %s\n' workload "" old new "" "new / old (least - most)"
for name; do measure "$name"; done
