#!/usr/bin/env bash
# scaling.sh BIN [WORKLOAD..]    how the time of BIN and of iets changes with the number of threads
# scaling.sh compare OLD NEW     two commits of the history, side by side. `rattle` there is this evaluator, built by another compiler
# scaling.sh commits             the commits of the history
#
# Each round runs all programs with all numbers of threads, one after the other, and each second round has the reverse order. No
# cache is used. All runs of a workload must give one result. The first run of each program is not counted, because it can wait
# for the disk. The programs:
#   nixeval   BIN with N threads. MORE='NAME=BIN2;..' adds other builds, and a NAME that starts with iets is a build of iets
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
# CPUS=8-15: only these processors, in both placements. CPUS=0-7,16-23 PLACE=packed CURVE='8 16' shows what the second hardware
#   threads of one L3 cache give.
# ONLY='nixeval;copies': only these programs. RAW=FILE keeps a line for each run, and ADD=yes goes on with the lines of an earlier
#   call with the same programs and the same placement. ROUNDS=0 then only makes the tables again. The columns:
#   workload program threads round instructions cycles ms cpu-ms rss-KiB all-KiB foreign-% hash user-ms sys-ms tasks starts
#
# Before the first run, each program evaluates equal items, as a set of many results and as one result, and the threads that run
# at the same time are counted. More than N, or one instead of several, is an error. Fewer are a choice of the program: "ran"
# shows them.
#
# RECORD=yes adds the numbers of BIN and of iets to scaling.csv, and replaces those of the same commit, machine, workload and
# placement. Rows with less than two undisturbed runs are left out. COMMIT=NAME is the commit of BIN. Default: the one of this
# folder, if BIN comes from it.
#
# The columns: "effic." is speedup / threads. "busy" is CPU time / time, so how many threads worked on average. "tasks" is the
# largest number of threads that existed, with those that wait. RSS is the largest process, "all" all processes. "runs" is the
# number of undisturbed runs, and only they count for the times: others used at most FOREIGN=25 % of the machine and of the cores
# of this run, and the run needed at most 1.25 times the cycles of the best such run of the row, because others can also slow
# down the memory. "!" means less than two undisturbed runs. The last lines leave these rows out. Each 10 % of foreign load make
# a run about 8 % slower, with any number of threads. So compare rows with nearly equal foreign load, or use FOREIGN=10.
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
  # A row for a summary. The value counts, because awk makes an empty element when a program reads one that is missing.
  function is_good(key, n) {return ms[key, n] > 0 && !noisy[key, n]}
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
  function start_of(key) {if (key ~ /(^|,)copies$/) sub(/copies$/, "nixeval", key); return key}'

if [ "${1:-}" = commits ]; then
  awk -F, 'NR > 1 {key = $1 "  " $2 "  " $3; if (!(key in seen)) order[++n] = key; if (!seen[key, $4]++) seen[key] = seen[key] " " $4}
    END {for (i = 1; i <= n; i++) print order[i] ": " seen[order[i]]}' "$history"
  exit
fi

if [ "${1:-}" = compare ]; then
  [ $# = 3 ] || { echo "compare needs two commits of the history" >&2; exit 2; }
  for commit in "$2" "$3"; do
    grep -q "^$commit," "$history" || { echo "the history has no commit $commit. It has:"; "$0" commits; exit 2; }
  done
  awk -F, -v old="$2" -v new="$3" "$curve"'
    NR == 1 || ($1 != old && $1 != new) {next}
    {
      if ($5 == "rattle") $5 = "nixeval"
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
          if (!ms[old "," key, n] || !ms[new "," key, n]) continue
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

wrong() { echo "$*" >&2; exit 2; }
[ $# != 0 ] || wrong "scaling.sh needs a program. The head of the file tells how to use it"
bin=$(full_path "$1"); shift
needs BASELINE
iets=$(full_path "$BASELINE")
is_part=${CPUS:+yes}
clean_env
. "$tests/measure.sh"
PLACE=${PLACE:-free} all_cpus=$CPUS
WHOLE=yes
case $PLACE in free | packed) ;; *) wrong "PLACE is free or packed" ;; esac
if [ "${QUICK:-}" = yes ]; then
  [ $# != 0 ] || set -- nixos-server nixos-plasma
  CURVE=${CURVE:-1 2 4 8 16} ROUNDS=${ROUNDS:-4} PATIENCE=${PATIENCE:-15}
else
  [ $# != 0 ] || set -- nixpkgs-hello nixos-minimal nixos-server nixos-plasma systems nixpkgs
  CURVE=${CURVE:-1 2 3 4 6 8 12 16 24 32}
fi
for name; do
  case $name in nixpkgs | systems | cross) ;; *) [ -e "$workloads/$name.nix" ] || wrong "there is no workload $name" ;; esac
done
for n in $CURVE; do [[ $n =~ ^[1-9][0-9]?$ ]] || wrong "CURVE has numbers from 1 to 99, and not $n"; done
raw=${RAW:-$work/raw}
[ "${ADD:-}" = yes ] || : >"$raw"
machine=$(sed -n 's/^model name[^:]*: *//p' /proc/cpuinfo | head -1 | tr -d ,)
if [ "${RECORD:-}" = yes ] && [ -z "${COMMIT:-}" ]; then
  # Another build with the name of this commit would make the history wrong.
  crates=$(dirname "$tests")/crates
  case $bin in "$(dirname "$tests")"/*) ;; *) wrong "RECORD needs COMMIT, the commit of $bin" ;; esac
  [ -z "$(find "$crates" -newer "$bin" -print -quit)" ] || wrong "$bin is older than the sources"
  COMMIT=$(git -C "$tests" rev-parse --short=8 HEAD)
  [ -z "$(git -C "$tests" status --porcelain -- "$crates")" ] || COMMIT+=+
fi
[ "${RECORD:-}" != yes ] || [[ $COMMIT =~ ^[0-9a-f]{7,40}[+]?$ ]] || wrong "$COMMIT is not the name of a commit"
[ "${RECORD:-}" != yes ] || [ -z "$is_part" ] || wrong "the history has only rows that could use all processors"

programs=("nixeval=$bin")
IFS=';' read -ra more <<<"${MORE:-}"
[ "${#more[@]}" = 0 ] || programs+=("${more[@]}")
programs+=("iets=$iets" "copies=$bin")
names=" $(printf '%s ' "${programs[@]%%=*}")"
[ "$(tr ' ' '\n' <<<"$names" | sort | uniq -d | grep .)" = "" ] || wrong "two programs have one name:$names"
IFS=';' read -ra only <<<"${ONLY:-}"
for name in "${only[@]}"; do [[ $names = *" $name "* ]] || wrong "ONLY has $name, but the programs are:$names"; done
is_wanted() { [ -z "${ONLY:-}" ] || [[ ";$ONLY;" = *";$1;"* ]]; }

# What the lines of the raw file belong to. ADD=yes with another build or placement would mix them.
identity() {
  local program
  echo "# placement $PLACE,$all_cpus"
  echo "# nixpkgs $(basename "$NIXPKGS")"
  for program in "${programs[@]}"; do echo "# ${program%%=*} $(sha256sum <"${program#*=}" | cut -c1-12)"; done
}
identity >"$work/identity"
awk 'NR == FNR {new[$2] = $3; next} /^#/ && $2 in new && new[$2] != $3 {print "RAW is from another " $2; bad = 1} END {exit bad}' \
  "$work/identity" "$raw" >&2 || exit 2
[ ! -s "$raw" ] || grep -q '^# placement' "$raw" || wrong "RAW does not say which programs it is from"
grep -vxFf "$raw" "$work/identity" >"$work/new-lines"
cat "$work/new-lines" >>"$raw"

# The processors, in the order in which PLACE=packed takes them.
packed=$(for range in ${CPUS//,/ }; do seq "${range%-*}" "${range#*-}"; done |
  awk 'NR == FNR {want[$1]; next} $1 in want {print second[$2]++, $3, $1}' - "$work/topology" |
  sort -n -k1,1 -k2,2 -k3,3 | cut -d' ' -f3)
place() { CPUS=$all_cpus; [ "$PLACE" = free ] || CPUS=$(head -"$1" <<<"$packed" | paste -sd,); }

# command_of PROGRAM N FILE    sets `words`
command_of() {
  case $1 in
    iets*) words=("${1#*=}" eval --impure --json --no-cache --workers "$2" "$3"); return ;;
    copies=*) words=(env NIXEVAL_WORKERS=1 NIXEVAL_COPIES="$2") ;;
    *) words=(env NIXEVAL_WORKERS="$2" NIXEVAL_COPIES=0) ;;
  esac
  words+=(NIXEVAL_STARTS="$work/starts" NIXEVAL_COUNTS="$work/events")
  words+=("${1#*=}" --eval --readonly-mode --strict --json --check helpers "$3")
}

# sample CPUS COMMAND..    how many threads ran, or waited for a processor, at the same time: the median of the samples.
# The most frequent number is wrong if other programs use all processors, and for a moment one thread too many can run.
sample() {
  local group cpus=$1 pid tids tid line running samples=0 above=0 seen=()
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
    [ "$running" = 0 ] || seen[running]=$((${seen[running]:-0} + 1)) samples=$((samples + 1))
    read -rt 0.002 -u 8
  done
  wait "$pid" || return
  for ((running = ${#tids[@]} + 99; running > 0; running--)); do
    above=$((above + ${seen[running]:-0}))
    [ $((2 * above)) -lt "$samples" ] || [ "$above" = 0 ] || break
  done
  echo "$running"
}

# count_threads PROGRAM N FORM    sets `count` and `words`. FORM is `many` or `one`: a program can have more threads for a set of
# many results than for one result. Fewer than 100 items start no helper.
count_threads() {
  local items="import $tests/nixpkgs/equal-items.nix { count = $((128 * $2)); }"
  [ "$3" = many ] || items="{ result = $items; }"
  echo "$items" >"$work/items.nix"
  place "$2"
  command_of "$1" "$2" "$work/items.nix"
  count=$(XDG_CACHE_HOME=/var/empty systemd-run --user --scope -q --expand-environment=no \
    bash -c "$(declare -f sample); sample \"\$@\"" - "$CPUS" "${words[@]}")
}

# prove_threads PROGRAM    writes lines "PROGRAM N COUNT" to $work/ran. Without 1 and 2, a setting that does nothing could look
# good, because the default of the program could be one of the other numbers.
prove_threads() {
  local name=${1%%=*} n form least text=
  for n in $(printf '%s\n' 1 2 $CURVE | sort -nu); do
    [ "$name$n" != copies1 ] || continue
    least=$n
    for form in many one; do
      [ "$name $form" != "copies one" ] || continue
      for _ in 1 2 3; do
        count_threads "$1" "$n" "$form"
        [ "$count" != "$n" ] || break
      done
      if [ "$name $n ${count:-0}" = "copies 2 1" ]; then echo "$name: the program makes none"; return 1; fi
      if [ -z "$count" ] || [ "$count" -gt "$n" ] || [ "$count" -lt $((n > 1 ? 2 : 1)) ]; then
        echo "$name: ${count:-no} threads ran instead of $n for $form of the results. The command: ${words[*]}" >&2
        exit 1
      fi
      [ "$count" -ge "$least" ] || least=$count
    done
    echo "$name $n $least" >>"$work/ran"
    text+=" $n"; [ "$least" = "$n" ] || text+=">$least"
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

# wait_if_noisy    after a run. Uses up `patience`. Another benchmark can run until then.
wait_if_noisy() {
  local before other start=$SECONDS
  read -r _ _ _ _ _ _ other _ <<<"$numbers"
  [ "${other%.*}" -ge "$FOREIGN" ] || return
  end_turn
  while [ "${other%.*}" -ge "$FOREIGN" ] && [ $((SECONDS - start)) -lt "$patience" ]; do
    before=$(busy)
    sleep 1
    other=$(foreign "$before" "$(busy)" 100 0)
  done
  wait_for_turn 2>/dev/null
  patience=$((patience - SECONDS + start))
}

# run_once WORKLOAD PROGRAM N    sets `numbers`. The last one is how often the evaluation started again, if the program tells it.
run_once() {
  local words
  place "$3"
  command_of "$2" "$3" "$work/$1.nix"
  : >"$work/starts"; : >"$work/events"
  if ! XDG_CACHE_HOME=/var/empty measured "${words[@]}"; then
    echo "${2%%=*} with $3 threads fails: $1" >&2
    tail -5 "$work/err" >&2
    exit 1
  fi
  numbers+=" $(cat "$work/starts" "$work/events" "$work/err" | grep -cE '^(again|new start)')"
}

measure() {
  local workload=$1 rounds most round program n runs=() patience=${PATIENCE:-300}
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
  wait_for_turn 2>/dev/null
  [ "$most" = 0 ] || for program in "${proved[@]}"; do run_once "$workload" "$program" 8; done
  end_turn
  for ((round = 1; round <= most; round++)); do
    [ "$round" -le "$rounds" ] || mapfile -t runs < <(still_noisy "$workload")
    [ "${#runs[@]}" != 0 ] || break
    # Other benchmarks can run between two rounds.
    wait_for_turn 2>/dev/null
    while read -r n program <&7; do
      run_once "$workload" "$program" "$n"
      echo "$workload ${program%%=*} $n $round $numbers" >>"$raw"
      wait_if_noisy
    done 7< <(if [ $((round % 2)) = 1 ]; then printf '%s\n' "${runs[@]}"; else printf '%s\n' "${runs[@]}" | tac; fi)
    end_turn
    cut -d' ' -f1 /proc/loadavg >>"$work/load"
  done
  echo
  echo "$workload: $((round - 1)) rounds in this call, placement $PLACE, load $(sort -g "$work/load" | sed -n '1p; $p' | paste -sd- | sed 's/-/ to /')"
  rows "$workload" >"$work/rows"
  if ! awk -v w="$workload" '$1 == w {seen[$12] = seen[$12] " " $2 "/" $3} END {for (h in seen) n++; if (n > 1) for (h in seen) print h seen[h]; exit n > 1}' "$raw"; then
    echo "THE RESULTS DIFFER"
    echo -n "$workload: THE RESULTS DIFFER; " >>"$work/short"
    status=1
    return
  fi
  table <"$work/rows"
  # An evaluation that starts again gives the right result, so only this number or the instructions show it.
  awk -v w="$workload" '
    $1 != w {next}
    {row = $2 " with " $3 " threads"; if (!(row in runs)) order[++n] = row; runs[row]++; if ($16) again[row]++}
    END {for (i = 1; i <= n; i++) if (again[order[i]]) print order[i] ": " again[order[i]] " of " runs[order[i]] " runs started again"}' "$raw"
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
          if (!ms[name, n]) continue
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
  awk -F, -v out="$work/good-rows" '
    BEGIN {printf "" >out}
    $5 !~ /^(nixeval|iets|copies)$/ {next}
    $20 < 2 {print $5 " with " $7 " threads is not added: less than two undisturbed runs"; next}
    {print >out}' "$work/rows"
  mv "$work/good-rows" "$work/rows"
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
