# Shared by bench.sh and scaling.sh, after lib.sh: the programs to evaluate, and one measured run.
perf=$(perf_path)
workloads=$tests/../../bench/workloads
NIXPKGS=$(nixpkgs_path)
export NIXPKGS NIX_PATH=nixpkgs=$NIXPKGS NIX_REMOTE=dummy://
CPUS=${CPUS:-0-$(($(nproc --all) - 1))} FOREIGN=${FOREIGN:-25}
work=$(scratch)
lscpu -p=CPU,CORE,CACHE | awk -F'[,:]' '/^[0-9]/ {print $1, $2, $NF}' >"$work/topology"

# One benchmark at a time on this machine.
exec 9>"${XDG_RUNTIME_DIR:-/tmp}/nixeval-bench.lock"
wait_for_turn() { flock -n 9 || { echo "another benchmark runs" >&2; flock 9; }; }
end_turn() { flock -u 9; }

# threads_setting N    the evaluator had two names for this setting. scaling.sh proves that one of them works.
threads_setting() { echo "NIXEVAL_THREADS=$1 NIXEVAL_WORKERS=$1"; }

# What each host of the workload `systems` has more than its base.
additions=(services.fail2ban services.chrony programs.zsh programs.mosh services.tailscale virtualisation.podman programs.fish
  services.syncthing services.avahi programs.wireshark services.fwupd services.smartd programs.tmux services.vnstat
  services.unbound services.prometheus.exporters.node)

# prepare WORKLOAD ROUND    writes $work/WORKLOAD.nix. Each round has another name for a host.
prepare() {
  local i base
  case $1 in
    start) echo '1 + 1' ;;
    nixpkgs) echo "import $tests/nixpkgs/chunk.nix { nixpkgs = $NIXPKGS; without = [ $(names_that_fail) ]; }" ;;
    cross) echo "import $tests/nixpkgs/cross.nix" ;;
    systems)
      echo "{"
      for i in "${!additions[@]}"; do
        case $((i % 8)) in 7) base=plasma ;; 1 | 3 | 5) base=server ;; *) base=minimal ;; esac
        sed "s/hostName = \"[a-z]*\";/hostName = \"host$i-$2\"; ${additions[i]}.enable = true;/" "$workloads/nixos-$base.nix" \
          >"$work/host$i.nix"
        echo "  host$i = import ./host$i.nix;"
      done
      echo "}" ;;
    *) sed "s/hostName = \"[a-z]*\"/hostName = \"host$2\"/" "$workloads/$1.nix" ;;
  esac >"$work/$1.nix"
}

# The clock ticks that all programs used on the cores of CPUS, and the number of the hardware threads of these cores. Then the
# same for the whole machine. A program on the second hardware thread of a core slows down the first one by a third.
busy() {
  awk -v cpus="$CPUS" '
    BEGIN {n = split(cpus, part, ","); for (i = 1; i <= n; i++) {m = split(part[i], c, "-"); for (k = c[1]; k <= c[m]; k++) want[k]}}
    NR == FNR {core["cpu" $1] = $2; if ($1 in want) used[$2]; next}
    $1 in core {ticks = $2 + $3 + $4 + $7 + $8; all += ticks; machine++; if (core[$1] in used) {own += ticks; threads++}}
    END {print own, threads, all, machine}' "$work/topology" /proc/stat
}

# foreign BEFORE AFTER CENTISECONDS CPU-MS    from two results of `busy`: how much of the cores of CPUS other programs used, in %.
# WHOLE=yes: or of the whole machine, if that is more.
foreign() {
  awk -v real="$3" -v cpu="$4" -v whole="${WHOLE:-}" '
    NR == 1 {own = $1; all = $3; next}
    {
      other = 100 * ($1 - own - cpu / 10) / (real * $2)
      if (whole == "yes") {machine = 100 * ($3 - all - cpu / 10) / (real * $4); if (machine > other) other = machine}
      printf "%.1f\n", other < 0 ? 0 : other
    }' <<<"$1"$'\n'"$2"
}

# Without the memory and the processes of the tools around a program.
idle_peak=0 idle_tasks=0
measure_tools() { measured true && idle_peak=$(cat "$work/peak") idle_tasks=$(($(cat "$work/tasks") - 1)); }

# measured COMMAND..    writes $work/{out,err}, and sets `numbers`:
#   instructions cycles ms cpu-ms rss-KiB all-KiB foreign-% hash user-ms sys-ms tasks
# rss is the largest process, all is the memory of all processes, and tasks is the largest number of threads of all processes.
measured() {
  local before after start end code cpu
  rm -f "$work/tasks"
  # The manager of the user can refuse a scope while the system changes its configuration.
  for _ in 1 2 3; do
    before=$(busy) start=$EPOCHREALTIME
    # shellcheck disable=SC2016 # the inner shell expands it
    systemd-run --user --scope -q -p MemoryMax="${MEMORY:-40G}" -p MemorySwapMax=0 taskset -c "$CPUS" bash -c '
      work=$1 perf=$2 time=$3; shift 3
      "$perf" stat -o "$work/counts" -e instructions:u,cycles:u -- \
        "$time" -q -o "$work/rss" -f %M "$@" >"$work/out" 2>"$work/err"
      code=$?
      group=/sys/fs/cgroup$(cut -d: -f3 /proc/self/cgroup)
      cat "$group/memory.peak" >"$work/peak"
      cat "$group/pids.peak" >"$work/tasks"
      exit $code' - "$work" "$perf" "$(type -P time)" "$@"
    code=$?
    after=$(busy) end=$EPOCHREALTIME
    [ ! -e "$work/tasks" ] || break
    sleep 1
  done
  [ $code = 0 ] || return $code
  cpu=$(awk '/seconds (user|sys)/ {sum += 1000 * $1} END {print sum}' "$work/counts")
  numbers=$(awk -v other="$(foreign "$before" "$after" $(((${end/./} - ${start/./}) / 10000)) "$cpu")" -v cpu="$cpu" \
    -v rss="$(tail -1 "$work/rss")" -v peak="$(($(cat "$work/peak") - idle_peak))" -v hash="$(sha256sum <"$work/out" | cut -c1-12)" \
    -v tasks="$(($(cat "$work/tasks") - idle_tasks))" '
    {gsub(",", "")}
    /instructions:u/ {ins = $1}
    /cycles:u/ {cyc = $1}
    /elapsed/ {wall = 1000 * $1}
    /seconds user/ {user = 1000 * $1}
    /seconds sys/ {sys = 1000 * $1}
    END {
      printf "%.0f %.0f %.2f %.1f %d %d %.1f %s %.1f %.1f %d\n", ins, cyc, wall, cpu, rss, peak / 1024, other, hash, user, sys, tasks
    }' "$work/counts")
}

# For awk. `list` has the places 1 to n.
median='
  function median(list, n,   i, k, t) {
    for (i = 2; i <= n; i++) {t = list[i]; for (k = i - 1; k > 0 && list[k] > t; k--) list[k + 1] = list[k]; list[k + 1] = t}
    return (list[int((n + 1) / 2)] + list[int(n / 2) + 1]) / 2
  }'
