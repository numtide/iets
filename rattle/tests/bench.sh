#!/usr/bin/env bash
# bench.sh BIN [WORKLOAD..]    time, instructions and memory of BIN and of iets, as users run them
#
# Each round runs all programs one after the other, and each second round has the reverse order. The programs:
#   rattle 1   BIN with one thread         iets 1   iets with --workers 1
#   rattle     BIN as it is                iets     iets as it is: at most 4 workers
#   MORE='NAME=VARIABLE=x BIN --option;NAME2=..' adds others, such as an earlier build.
# The caches (MODES='none cold warm edit'):
#   none   no cache is read or written        warm   the same question again
#   cold   the first run with an empty cache  edit   the host has a new name since the last run
# The workloads: start (1 + 1), nixpkgs-hello, nixos-minimal, nixos-server, nixos-plasma, nixpkgs (all of it, as JSON), cross (a
# package in 54 package sets). Default: start nixpkgs-hello nixos-server nixpkgs.
#
# ROUNDS=10, but 3 for nixpkgs and cross. CPUS=0-31: the processors. ONLY='rattle 1;iets 1': only these programs.
# Other programs disturb the time and the cycles. So these two come only from runs in which others used at most FOREIGN=25 % of
# CPUS, if there are such runs. For a claim about cycles, use one processor: CPUS=2 FOREIGN=5 ROUNDS=20 ONLY='rattle 1;iets 1'.
# Compare instructions first. The place of the code alone changes the cycles of a build by 4 to 5 %.
#
# RSS is the largest process, and "all" is the memory of all processes, with that of the system for them.
# RAW=FILE keeps a line for each run: workload mode program round instructions cycles ms cpu-ms rss-KiB all-KiB foreign-% hash
set -u
. "$(dirname "$0")/lib.sh"
bin=$(full_path "$1"); shift
iets=$(full_path "$BASELINE")
clean_env
[ $# != 0 ] || set -- start nixpkgs-hello nixos-server nixpkgs
CPUS=${CPUS:-0-$(($(nproc --all) - 1))} FOREIGN=${FOREIGN:-25} MODES=${MODES:-none cold warm edit}
perf=$(perf_path)
workloads=$tests/../../bench/workloads
NIXPKGS=$(nixpkgs_path)
export NIXPKGS NIX_PATH=nixpkgs=$NIXPKGS NIX_REMOTE=dummy://
work=$(scratch)
raw=${RAW:-$work/raw}
: >"$raw"
# One benchmark at a time on this machine.
exec 9>"${XDG_RUNTIME_DIR:-/tmp}/nixeval-bench.lock"
flock -n 9 || { echo "another benchmark runs" >&2; flock 9; }

IFS=';' read -ra programs <<<"${MORE:-}"
programs+=("rattle 1=NIXEVAL_THREADS=1 $bin" "rattle=$bin" "iets 1=$iets" "iets=$iets")
is_wanted() { [ -z "${ONLY:-}" ] || [[ ";$ONLY;" = *";$1;"* ]]; }

# prepare WORKLOAD ROUND    writes the program. Each round has another name for a host.
prepare() {
  case $1 in
    start) echo '1 + 1' ;;
    nixpkgs) echo "import $tests/nixpkgs/chunk.nix { nixpkgs = $NIXPKGS; without = [ $(names_that_fail) ]; }" ;;
    cross) echo "import $tests/nixpkgs/cross.nix" ;;
    *) sed "s/hostName = \"[a-z]*\"/hostName = \"host$2\"/" "$workloads/$1.nix" ;;
  esac >"$work/$1.nix"
}
has_edit() { [[ $1 = nixos-* ]]; }

# command_of PROGRAM MODE WORKLOAD    sets `words`
command_of() {
  local name=${1%%=*}
  # shellcheck disable=SC2206 # the program is a list of words
  words=(env ${1#*=})
  if [[ $name = iets* ]]; then
    words+=(eval --impure --json)
    [ "$name" != "iets 1" ] || words+=(--workers 1)
    [ "$2" != none ] || words+=(--no-cache)
  else
    words+=(--eval --readonly-mode --strict --json)
    [ "$2" != none ] || words+=(--check helpers)
  fi
  words+=("$work/$3.nix")
}

# Clock ticks that all programs used on CPUS.
busy() {
  awk -v cpus="$CPUS" '
    BEGIN {n = split(cpus, part, ","); for (i = 1; i <= n; i++) {m = split(part[i], c, "-"); for (k = c[1]; k <= c[m]; k++) want["cpu" k] = 1}}
    $1 in want {sum += $2 + $3 + $4 + $7 + $8}
    END {print sum}' /proc/stat
}
processors=$(taskset -c "$CPUS" nproc)

# measured COMMAND..    writes $work/{out,err,counts,rss,peak}
measured() {
  # shellcheck disable=SC2016 # the inner shell expands it
  systemd-run --user --scope -q -p MemoryMax="${MEMORY:-40G}" -p MemorySwapMax=0 taskset -c "$CPUS" bash -c '
    work=$1 perf=$2 time=$3; shift 3
    "$perf" stat -o "$work/counts" -e instructions:u,cycles:u -- \
      "$time" -q -o "$work/rss" -f %M "$@" >"$work/out" 2>"$work/err"
    code=$?
    cat "/sys/fs/cgroup$(cut -d: -f3 /proc/self/cgroup)/memory.peak" >"$work/peak"
    exit $code' - "$work" "$perf" "$(type -P time)" "$@"
}

# run PROGRAM MODE WORKLOAD ROUND CACHE    adds a line to the raw file
run() {
  local name=${1%%=*} words before ticks start=$EPOCHREALTIME end
  command_of "$1" "$2" "$3"
  before=$(busy)
  if ! XDG_CACHE_HOME=$5 measured "${words[@]}"; then
    echo "$name fails: $3, $2" >&2
    tail -5 "$work/err" >&2
    exit 1
  fi
  ticks=$(($(busy) - before)) end=$EPOCHREALTIME
  awk -v key="$3 $2 ${name// /_} $4" -v ticks="$ticks" -v real=$(((${end/./} - ${start/./}) / 10000)) -v cpus="$processors" \
    -v rss="$(tail -1 "$work/rss")" -v peak="$(($(cat "$work/peak") - idle_peak))" -v hash="$(sha256sum <"$work/out" | cut -c1-12)" '
    {gsub(",", "")}
    /instructions:u/ {ins = $1}
    /cycles:u/ {cyc = $1}
    /elapsed/ {wall = 1000 * $1}
    /seconds (user|sys)/ {cpu += 1000 * $1}
    END {
      other = 100 * (ticks - cpu / 10) / (real * cpus)
      if (other < 0) other = 0
      printf "%s %.0f %.0f %.2f %.1f %d %d %.1f %s\n", key, ins, cyc, wall, cpu, rss, peak / 1024, other, hash
    }' "$work/counts" >>"$raw"
}

# one PROGRAM MODE WORKLOAD ROUND    a measured run, after the runs that its mode needs
one() {
  local name=${1%%=*} cache
  cache=$work/cache/${name// /_}-$3-$2
  case $2 in
    none) cache=/var/empty ;;
    cold) rm -rf "$cache"; mkdir -p "$cache" ;;
    warm) ask_before "$1" "$2" "$3" "$cache" ;;
    edit)
      prepare "$3" "$4-before"
      ask_before "$1" "$2" "$3" "$cache"
      prepare "$3" "$4" ;;
  esac
  run "$@" "$cache"
}

# Two times, because a program can write its cache only when it sees a question again.
ask_before() {
  local words
  command_of "$1" "$2" "$3"
  mkdir -p "$4"
  XDG_CACHE_HOME=$4 taskset -c "$CPUS" "${words[@]}" >/dev/null 2>&1
  XDG_CACHE_HOME=$4 taskset -c "$CPUS" "${words[@]}" >/dev/null 2>&1
  # What it writes in the background must be ready.
  sleep "${WAIT:-0.3}"
}

measure() {
  local workload=$1 rounds round mode i order
  case $workload in nixpkgs | cross) rounds=${ROUNDS:-3} ;; *) rounds=${ROUNDS:-10} ;; esac
  : >"$work/load"
  for ((round = 1; round <= rounds; round++)); do
    prepare "$workload" "$round"
    order=("${!programs[@]}")
    [ $((round % 2)) = 1 ] || mapfile -t order < <(printf '%s\n' "${order[@]}" | tac)
    for mode in $MODES; do
      [ "$mode" != edit ] || has_edit "$workload" || continue
      for i in "${order[@]}"; do
        ! is_wanted "${programs[i]%%=*}" || one "${programs[i]}" "$mode" "$workload" "$round"
      done
    done
    cut -d' ' -f1 /proc/loadavg >>"$work/load"
  done
  report "$workload" "$rounds"
}

report() {
  echo
  echo "$1: $2 rounds, load $(sort -g "$work/load" | head -1) to $(sort -g "$work/load" | tail -1)," \
    "other programs used $(awk -v w="$1" '$1 == w {sum += $11; n++} END {printf "%.0f", sum / n}' "$raw") % of the processors $CPUS"
  # In each round, all programs and modes must give one result.
  awk -v w="$1" '
    $1 == w {if ($4 in hash && hash[$4] != $12) bad = 1; hash[$4] = $12}
    END {if (bad) print "THE RESULTS DIFFER"; exit bad}' "$raw" || status=1
  awk -v w="$1" -v foreign="$FOREIGN" '
    function median(list, n,   i, k, t) {
      for (i = 2; i <= n; i++) {t = list[i]; for (k = i - 1; k > 0 && list[k] > t; k--) list[k + 1] = list[k]; list[k + 1] = t}
      return (list[int((n + 1) / 2)] + list[int(n / 2) + 1]) / 2
    }
    # The median of one column. `is_time`: without the runs with too much foreign load, if there are others. Sets `least`.
    function middle(row, column, is_time,   i, n, list, result) {
      for (i = 1; i <= runs[row]; i++) if (!is_time || !quiet[row] || data[row, i, 11] <= foreign) list[++n] = data[row, i, column]
      result = median(list, n)
      least = list[1]
      return result
    }
    # The median of the ratios of the runs of one round.
    function ratio(row, other, column,   i, n, list) {
      for (i = 1; i <= runs[row]; i++) if (data[other, i, column]) list[++n] = data[row, i, column] / data[other, i, column]
      return n ? sprintf("%.2f", median(list, n)) : "-"
    }
    $1 != w {next}
    {
      row = $2 SUBSEP $3
      if (!(row in runs)) {order[++rows] = row; mode[row] = $2; name[row] = $3}
      runs[row]++; all_runs++
      for (i = 5; i <= 11; i++) data[row, runs[row], i] = $i
      if ($11 <= foreign) quiet[row]++; else noisy++
    }
    END {
      printf "%-5s %-10s %9s %9s %9s %9s %9s %8s %8s   %s\n", "cache", "program", "time ms", "least", "instr. M", "cycles M", "CPU ms", "RSS MB", "all MB", "time and instructions against"
      for (r = 1; r <= rows; r++) {
        row = order[r]
        time = middle(row, 7, 1)
        printf "%-5s %-10s %9.1f %9.1f", mode[row], name[row], time, least
        printf " %9.1f %9.1f %9.1f", middle(row, 5) / 1e6, middle(row, 6, 1) / 1e6, middle(row, 8, 1)
        printf " %8.1f %8.1f", middle(row, 9) / 976.5625, middle(row, 10) / 976.5625
        other = name[row] ~ /1$/ ? "iets_1" : "iets"
        if (name[row] !~ /^iets/ && ((mode[row] SUBSEP other) in runs))
          printf "   %-6s %s %s", other, ratio(row, mode[row] SUBSEP other, 7), ratio(row, mode[row] SUBSEP other, 5)
        print ""
      }
      if (noisy) printf "%d of %d runs had more than %s %% of foreign load\n", noisy, all_runs, foreign
    }' "$raw"
}

# Without the memory of the tools around a program.
idle_peak=0
measured true
idle_peak=$(cat "$work/peak")
for program in "${programs[@]}"; do ! is_wanted "${program%%=*}" || echo "${program%%=*}: ${program#*=}"; done
status=0
for name; do measure "$name"; done
exit $status
