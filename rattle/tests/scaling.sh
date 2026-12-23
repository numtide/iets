#!/usr/bin/env bash
# scaling.sh BIN [WORKLOAD..]    how the time of BIN and of iets changes with the number of threads
# scaling.sh compare OLD NEW     two commits of the history, side by side
# scaling.sh commits             the commits of the history
#
# Each round runs all programs with all numbers of threads, one after the other, and each second round has the reverse order. No
# cache is used. All runs of a workload must give one result. The programs:
#   rattle    BIN with N threads. MORE='NAME=BIN2;..' adds other builds
#   copies    BIN with one thread and N copies of the process, only for `systems`, and only if BIN can make copies
#   iets      iets with --workers N
# The workloads: nixpkgs-hello nixos-minimal nixos-server nixos-plasma systems (16 NixOS hosts in one set) nixpkgs (all of it).
# Default: all of them. That takes about 30 minutes, and systems and nixpkgs need most of it. So name one workload at a time.
#
# QUICK=yes: nixos-server and nixos-plasma with 1 2 4 8 16 threads, in about one minute.
# CURVE='1 2 3 4 6 8 12 16 24 32': the numbers of threads. ROUNDS=10, but 3 for systems and nixpkgs, and 4 with QUICK.
#   Without QUICK, up to the same number of rounds more for the rows that other programs disturbed.
# PATIENCE=300, but 15 with QUICK: after a run that others disturbed, wait until they use less, for each workload together at most
#   so many seconds.
# PLACE=free: the system places the threads, as for users. PLACE=packed: N threads get N processors, first one of each core that
#   shares the first L3 cache, then those of the next L3 cache, then the second hardware threads.
# ONLY='rattle;copies': only these programs. RAW=FILE keeps a line for each run, and ADD=yes goes on with the lines of an earlier
#   call for the same BIN. The columns:
#   workload program threads round instructions cycles ms cpu-ms rss-KiB all-KiB foreign-% hash user-ms sys-ms tasks
#
# Before the first run, each program evaluates a set of equal items, and the threads that run at the same time are counted. More
# than N, or one instead of several, is an error. Fewer are a choice of the program: "ran" shows them.
#
# RECORD=yes adds the numbers to scaling.csv, and replaces those of the same commit, machine, workload and placement.
# COMMIT=NAME is the commit of BIN. Default: the one of this folder, if BIN comes from it.
#
# The columns: "effic." is speedup / threads. "busy" is CPU time / time, so how many threads worked on average. "tasks" is the
# largest number of threads that existed, with those that wait. RSS is the largest process, "all" all processes. "runs" is the
# number of undisturbed runs, and only they count for the times: others used at most FOREIGN=25 % of the processors, and the run
# needed at most 1.25 times the cycles of the best such run of the row, because others can also slow down the memory. "!" means
# less than two undisturbed runs. The last lines leave these rows out.
# "Not parallel" is the part s of Amdahl's law, time(n) = time(1) * (s + (1 - s) / n), with the least squares up to 8 threads.
# It contains what the threads cost, too.
set -u
. "$(dirname "$0")/lib.sh"
history=${HISTORY:-$tests/scaling.csv}
header=commit,date,machine,workload,program,placement,threads,ms,cpu_ms,mb,foreign,least_ms,user_ms,sys_ms,instructions_m,cycles_m,all_mb,ran,tasks,runs

# For awk: the rows of a curve are ms[key, n], and numbers[1..count] has each n, from the smallest to the largest. noisy[key, n]
# means less than two undisturbed runs. Such a time can be wrong by a factor of 4.
curve='
  # The result is in %, or "-". Sets `off` to a text about the largest difference between a time and the law.
  function not_parallel(key,   one, i, n, x, y, above, below, s, points, most) {
    if (!is_good(start_of(key), 1)) return "-"
    one = ms[start_of(key), 1]
    for (i = 1; i <= count; i++) {
      n = numbers[i]
      if (n < 2 || n > 8 || !is_good(key, n)) continue
      x = 1 - 1 / n; y = ms[key, n] / one - 1 / n
      above += x * y; below += x * x; points++
    }
    if (!below) return "-"
    s = above / below
    for (i = 1; i <= count; i++) {
      n = numbers[i]
      if (n < 2 || n > 8 || !is_good(key, n)) continue
      y = 100 * (ms[key, n] / one / (s + (1 - s) / n) - 1)
      if (y < 0) y = -y
      if (y > most) most = y
    }
    off = points > 1 ? sprintf(" (the law is off by at most %.0f %%)", most) : ""
    return 100 * s
  }
  # A row for a summary.
  function is_good(key, n) {return (key, n) in ms && !noisy[key, n]}
  # The number of threads with the least time. Sets `enough`: the smallest number that needs at most 5 % more.
  function best(key,   i, n, b) {
    for (i = 1; i <= count; i++) {n = numbers[i]; if (is_good(key, n) && (!b || ms[key, n] < ms[key, b])) b = n}
    for (i = count; i >= 1; i--) {n = numbers[i]; if (is_good(key, n) && ms[key, n] <= 1.05 * ms[key, b]) enough = n}
    return b
  }
  function add_number(n,   i) {
    for (i = 1; i <= count; i++) if (numbers[i] == n) return
    for (i = count++; i >= 1 && numbers[i] > n; i--) numbers[i + 1] = numbers[i]
    numbers[i + 1] = n
  }
  # One copy of the process is the same as one thread.
  function start_of(key) {sub(/copies$/, "rattle", key); return key}'

if [ "${1:-}" = commits ]; then
  awk -F, 'NR > 1 {key = $1 "  " $2 "  " $3; if (!(key in seen)) order[++n] = key; if (!seen[key, $4]++) seen[key] = seen[key] " " $4}
    END {for (i = 1; i <= n; i++) print order[i] ": " seen[order[i]]}' "$history"
  exit
fi

if [ "${1:-}" = compare ]; then
  for commit in "$2" "$3"; do
    grep -q "^$commit," "$history" || { echo "the history has no commit $commit. It has:"; "$0" commits; exit 2; }
  done
  awk -F, -v old="$2" -v new="$3" "$curve"'
    NR == 1 || ($1 != old && $1 != new) {next}
    {
      key = $3 "," $4 "," $6 "," $5
      if (!(key in seen)) {seen[key]; keys[++rows] = key}
      add_number($7)
      ms[$1 "," key, $7] = $8; noisy[$1 "," key, $7] = $20 < 2; cpu[$1 "," key, $7] = $9; mb[$1 "," key, $7] = $17
    }
    function pair(list, key, n) {return sprintf("%7.0f %7.0f %+6.0f%%", list[old "," key, n], list[new "," key, n], 100 * (list[new "," key, n] / list[old "," key, n] - 1))}
    END {
      for (r = 1; r <= rows; r++) {
        key = keys[r]; found = 0
        split(key, name, ",")
        for (i = 1; i <= count; i++) {
          n = numbers[i]
          if (!((old "," key, n) in ms) || !((new "," key, n) in ms)) continue
          if (!found++) {
            printf "\n%s, %s, %s, %s: %s and %s\n", name[2], name[4], name[3], name[1], old, new
            printf "%7s %23s %15s %23s %23s\n", "threads", "time ms", "speedup", "CPU ms", "all MB"
          }
          a = ms[start_of(old "," key), 1]; b = ms[start_of(new "," key), 1]
          printf "%7d %s", n, pair(ms, key, n)
          if (a && b) printf " %7.2f %7.2f", a / ms[old "," key, n], b / ms[new "," key, n]
          else printf " %7s %7s", "-", "-"
          printf " %s %s%s\n", pair(cpu, key, n), pair(mb, key, n), noisy[old "," key, n] || noisy[new "," key, n] ? " !" : ""
        }
        if (!found) continue
        shown++
        a = not_parallel(old "," key); b = not_parallel(new "," key)
        if (a != "-" && b != "-") printf "not parallel: %.1f %% and %.1f %%. ", a, b
        a = best(old "," key); b = best(new "," key)
        if (a && b) printf "best: %d threads with %.0f ms and %d with %.0f ms", a, ms[old "," key, a], b, ms[new "," key, b]
        print ""
      }
      if (!shown) {print "the two commits have no measured row in common"; exit 1}
    }' "$history"
  exit
fi

bin=$(full_path "$1"); shift
iets=$(full_path "$BASELINE")
clean_env
. "$tests/measure.sh"
PLACE=${PLACE:-free} all_cpus=$CPUS
case $PLACE in free | packed) ;; *) echo "PLACE is free or packed" >&2; exit 2 ;; esac
if [ "${QUICK:-}" = yes ]; then
  [ $# != 0 ] || set -- nixos-server nixos-plasma
  CURVE=${CURVE:-1 2 4 8 16} ROUNDS=${ROUNDS:-4} PATIENCE=${PATIENCE:-15}
else
  [ $# != 0 ] || set -- nixpkgs-hello nixos-minimal nixos-server nixos-plasma systems nixpkgs
  CURVE=${CURVE:-1 2 3 4 6 8 12 16 24 32}
fi
raw=${RAW:-$work/raw}
[ "${ADD:-}" = yes ] || : >"$raw"
machine=$(sed -n 's/^model name[^:]*: *//p' /proc/cpuinfo | head -1 | tr -d ,)
if [ "${RECORD:-}" = yes ] && [ -z "${COMMIT:-}" ]; then
  # A build of another folder with the name of this commit would make the history wrong.
  case $bin in "$(dirname "$tests")"/*) ;; *) echo "RECORD needs COMMIT, the commit of $bin" >&2; exit 2 ;; esac
  COMMIT=$(git -C "$tests" rev-parse --short=8 HEAD)
  [ -z "$(git -C "$tests" status --porcelain -- "$(dirname "$tests")/crates")" ] || COMMIT+=+
fi

programs=("rattle=$bin")
IFS=';' read -ra more <<<"${MORE:-}"
[ "${#more[@]}" = 0 ] || programs+=("${more[@]}")
programs+=("iets=$iets" "copies=$bin")
is_wanted() { [ -z "${ONLY:-}" ] || [[ ";$ONLY;" = *";$1;"* ]]; }

# The processors, in the order in which PLACE=packed takes them.
packed=$(lscpu -p=CPU,CORE,CACHE | awk -F'[,:]' '/^[0-9]/ {print second[$2]++, $NF, $1}' | sort -n -k1,1 -k2,2 -k3,3 | cut -d' ' -f3)
place() { CPUS=$all_cpus; [ "$PLACE" = free ] || CPUS=$(head -"$1" <<<"$packed" | paste -sd,); }

# command_of PROGRAM N FILE    sets `words`
command_of() {
  # shellcheck disable=SC2046 # the settings are words
  case $1 in
    iets=*) words=("${1#*=}" eval --impure --json --no-cache --workers "$2" "$3"); return ;;
    copies=*) words=(env $(threads_setting 1) NIXEVAL_COPIES="$2") ;;
    *) words=(env $(threads_setting "$2") NIXEVAL_COPIES=0) ;;
  esac
  words+=("${1#*=}" --eval --readonly-mode --strict --json --check helpers "$3")
}

# sample CPUS COMMAND..    the number of threads that ran, or waited for a processor, in most of the samples
sample() {
  local group cpus=$1 pid tids tid line running most=0 result=0 seen=()
  group=/sys/fs/cgroup$(cut -d: -f3 /proc/self/cgroup); shift
  exec 8<> <(:)
  taskset -c "$cpus" "$@" >/dev/null 2>&1 &
  pid=$!
  while [ -d "/proc/$pid" ]; do
    mapfile -t tids <"$group/cgroup.threads"
    running=0
    for tid in "${tids[@]}"; do
      [ "$tid" != $$ ] && { read -r line <"/proc/$tid/stat"; } 2>/dev/null || continue
      line=${line##*) }
      [ "${line::1}" != R ] || running=$((running + 1))
    done
    seen[running]=$((${seen[running]:-0} + 1))
    if [ "$running" != 0 ] && [ "${seen[running]}" -gt "$most" ]; then most=${seen[running]} result=$running; fi
    read -rt 0.002 -u 8
  done
  wait "$pid" && echo "$result"
}

# count_threads PROGRAM N    sets `count` and `words`. Fewer than 100 items start no helper.
count_threads() {
  echo "import $tests/nixpkgs/equal-items.nix { count = $((128 * $2)); }" >"$work/items.nix"
  place "$2"
  command_of "$1" "$2" "$work/items.nix"
  count=$(XDG_CACHE_HOME=/var/empty systemd-run --user --scope -q --expand-environment=no \
    bash -c "$(declare -f sample); sample \"\$@\"" - "$CPUS" "${words[@]}")
}

# prove_threads PROGRAM    writes lines "PROGRAM N COUNT" to $work/ran. Without 1 and 2, a setting that does nothing could look
# good, because the default of the program could be one of the other numbers.
prove_threads() {
  local name=${1%%=*} n text=
  for n in $(printf '%s\n' 1 2 $CURVE | sort -nu); do
    [ "$name$n" != copies1 ] || continue
    for _ in 1 2 3; do
      count_threads "$1" "$n"
      [ "$count" != "$n" ] || break
    done
    if [ "$name $n ${count:-0}" = "copies 2 1" ]; then echo "$name: the program makes none"; return 1; fi
    if [ -z "$count" ] || [ "$count" -gt "$n" ] || { [ "$n" -gt 1 ] && [ "$count" -lt 2 ]; }; then
      echo "$name: ${count:-no} threads ran instead of $n. The command: ${words[*]}" >&2
      exit 1
    fi
    echo "$name $n $count" >>"$work/ran"
    text+=" $n"; [ "$count" = "$n" ] || text+=">$count"
  done
  echo "$name: ${1#*=}. Threads that ran at the same time:$text"
}

# still_noisy WORKLOAD    those of `runs` that have less than two undisturbed runs
still_noisy() {
  local run program
  rows "$1" >"$work/rows"
  for run in "${runs[@]}"; do
    program=${run#* }
    awk -F, -v name="${program%%=*}" -v n="${run%% *}" '$5 == name && $7 == n && $20 >= 2 {found = 1} END {exit found}' "$work/rows" &&
      echo "$run"
  done
}

# wait_if_noisy    after a run. Uses up `patience`.
wait_if_noisy() {
  local before foreign start=$SECONDS
  read -r _ _ _ _ _ _ foreign _ <<<"$numbers"
  while [ "${foreign%.*}" -ge "$FOREIGN" ] && [ $((SECONDS - start)) -lt "$patience" ]; do
    before=$(busy)
    sleep 1
    foreign=$((($(busy) - before) / $(taskset -c "$CPUS" nproc)))
  done
  patience=$((patience - SECONDS + start))
}

measure() {
  local workload=$1 rounds most round words program n runs=() patience=${PATIENCE:-300}
  case $workload in nixpkgs | systems | cross) rounds=${ROUNDS:-3} ;; *) rounds=${ROUNDS:-10} ;; esac
  most=$((2 * rounds)); [ "${QUICK:-}" != yes ] || most=$rounds
  prepare "$workload" 1
  for n in $CURVE; do
    for program in "${proved[@]}"; do
      [[ $program != copies=* ]] || { [ "$workload" = systems ] && [ "$n" -gt 1 ] && [ "$n" -le 16 ]; } || continue
      runs+=("$n $program")
    done
  done
  : >"$work/load"
  for ((round = 1; round <= most; round++)); do
    [ "$round" -le "$rounds" ] || mapfile -t runs < <(still_noisy "$workload")
    [ "${#runs[@]}" != 0 ] || break
    # Other benchmarks can run between two rounds.
    wait_for_turn 2>/dev/null
    while read -r n program <&7; do
      place "$n"
      command_of "$program" "$n" "$work/$workload.nix"
      if ! XDG_CACHE_HOME=/var/empty measured "${words[@]}"; then
        echo "${program%%=*} with $n threads fails: $workload" >&2
        tail -5 "$work/err" >&2
        exit 1
      fi
      echo "$workload ${program%%=*} $n $round $numbers" >>"$raw"
      wait_if_noisy
    done 7< <(if [ $((round % 2)) = 1 ]; then printf '%s\n' "${runs[@]}"; else printf '%s\n' "${runs[@]}" | tac; fi)
    end_turn
    cut -d' ' -f1 /proc/loadavg >>"$work/load"
  done
  echo
  echo "$workload: $((round - 1)) rounds, placement $PLACE, load $(sort -g "$work/load" | head -1) to $(sort -g "$work/load" | tail -1)"
  rows "$workload" >"$work/rows"
  if ! awk -v w="$workload" '$1 == w {seen[$12] = seen[$12] " " $2 "/" $3} END {for (h in seen) n++; if (n > 1) for (h in seen) print h seen[h]; exit n > 1}' "$raw"; then
    echo "THE RESULTS DIFFER"
    echo -n "$workload: THE RESULTS DIFFER; " >>"$work/short"
    status=1
    return
  fi
  table <"$work/rows"
  # An evaluation that starts again gives the right result, so only the instructions show it.
  awk -F, '
    $5 == name && before > 1.2 * $15 {
      printf "%s: %d threads need %.2f times the instructions of %d. Does the evaluation start again?\n", name, threads, before / $15, $7
    }
    {name = $5; threads = $7; before = $15}' "$work/rows"
  [ "${RECORD:-}" != yes ] || record
}

# rows WORKLOAD    the lines of the history, from the raw file
rows() {
  awk -v w="$1" -v foreign="$FOREIGN" -v start="${COMMIT:-?},$(date -u +%F),$machine" -v place="$PLACE" "$median"'
    # Sets `least`. Disturbed runs do not count, if there are others.
    function middle(row, column, is_time,   i, n, list, result) {
      for (i = 1; i <= runs[row]; i++) if (!is_time || !quiet[row] || is_quiet(row, i)) list[++n] = data[row, i, column]
      result = median(list, n); least = list[1]
      return result
    }
    function is_quiet(row, i) {return data[row, i, 11] <= foreign && data[row, i, 6] <= 1.25 * cycles[row]}
    FILENAME != "-" {ran[$1 " " $2] = $3; next}
    $1 != w {next}
    {
      row = $2 " " $3
      if (!(row in runs)) order[++rows] = row
      runs[row]++
      for (i = 5; i <= 15; i++) data[row, runs[row], i] = $i
      if ($11 <= foreign && (!cycles[row] || $6 < cycles[row])) cycles[row] = $6
    }
    END {
      for (r = 1; r <= rows; r++) {
        row = order[r]; split(row, name, " ")
        for (i = 1; i <= runs[row]; i++) quiet[row] += is_quiet(row, i)
        time = middle(row, 7, 1); shortest = least
        printf "%s,%s,%s,%s,%d,%.1f,%.0f,%.0f,%.0f", start, w, name[1], place, name[2], time, middle(row, 8, 1),
          middle(row, 9) / 976.5625, middle(row, 11, 1)
        printf ",%.1f,%.0f,%.0f,%.0f,%.0f,%.0f,%d,%d,%d\n", shortest, middle(row, 13, 1), middle(row, 14, 1), middle(row, 5) / 1e6,
          middle(row, 6, 1) / 1e6, middle(row, 10) / 976.5625, ran[row], middle(row, 15), quiet[row]
      }
    }' "$work/ran" - <"$raw" | sort -t, -s -k5,5r -k7,7n
}

# table    for a reader. Adds a part to $work/short, the last line of all output.
table() {
  awk -F, -v short="$work/short" "$curve"'
    {
      if (!($5 in seen)) {seen[$5]; names[++programs] = $5}
      add_number($7)
      ms[$5, $7] = $8; noisy[$5, $7] = $20 < 2; line[$5, $7] = $0; workload = $4
    }
    END {
      printf "%-8s %7s %4s %8s %8s %7s %6s %5s %7s %6s %8s %8s %6s %6s %5s %4s %7s\n", "program", "threads", "ran", "ms", "least", "speedup",
        "effic.", "busy", "user ms", "sys ms", "instr. M", "cycles M", "RSS MB", "all MB", "tasks", "runs", "foreign"
      for (p = 1; p <= programs; p++) {
        name = names[p]; one = ms[start_of(name), 1]
        for (i = 1; i <= count; i++) {
          n = numbers[i]
          if (!((name, n) in ms)) continue
          split(line[name, n], f, ",")
          speedup = one ? sprintf("%.2f%s", one / f[8], noisy[start_of(name), 1] ? "?" : "") : "-"
          printf "%-8s %7d %4d %8.1f %8.1f %7s %6s %5.1f %7.0f %6.0f %8.0f %8.0f %6.0f %6.0f %5d %4d %5.0f %%%s\n", name, n, f[18], f[8], f[12],
            speedup, one ? sprintf("%.2f", one / f[8] / n) : "-", f[9] / f[8], f[13], f[14], f[15], f[16], f[10], f[17], f[19], f[20],
            f[11], f[20] < 2 ? " !" : ""
        }
      }
      for (p = 1; p <= programs; p++) {
        name = names[p]; b = best(name); s = not_parallel(name)
        text = s == "-" ? "" : sprintf(", not parallel: %.0f %%", s)
        if (!b) print name ": other programs disturbed too many runs"
        if (!b) {printf "%s %s disturbed; ", workload, name >>short; continue}
        printf "%s: best with %d threads, %.0f ms", name, b, ms[name, b]
        if (enough != b) printf ", but %d threads need at most 5 %% more", enough
        if (s != "-") printf ". Not parallel: %.1f %%%s", s, off
        print ""
        if (s != "-") text = sprintf(" %.2fx%s", ms[start_of(name), 1] / ms[name, b], text)
        printf "%s %s %d threads %.0f ms%s; ", workload, name, b, ms[name, b], text >>short
      }
    }'
}

record() {
  [ -s "$history" ] || echo "$header" >"$history"
  awk -F, 'NR == FNR {new[$1, $3, $4, $5, $6, $7]; next} !(($1, $3, $4, $5, $6, $7) in new)' "$work/rows" "$history" >"$work/history"
  cat "$work/history" "$work/rows" >"$history"
  echo "added to $history as $COMMIT"
}

wait_for_turn
measure_tools
proved=()
: >"$work/ran"
: >"$work/short"
for program in "${programs[@]}"; do
  is_wanted "${program%%=*}" || continue
  [[ $program != copies=* || " $* " = *" systems "* ]] || continue
  ! prove_threads "$program" || proved+=("$program")
done
end_turn
status=0
for name; do measure "$name"; done
echo
sed 's/; $/\n/' "$work/short"
exit $status
