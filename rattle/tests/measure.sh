# Shared by bench.sh and scaling.sh, after lib.sh: the programs to evaluate, and one measured run.
perf=$(perf_path)
workloads=$tests/../../bench/workloads
NIXPKGS=$(nixpkgs_path)
export NIXPKGS NIX_PATH=nixpkgs=$NIXPKGS NIX_REMOTE=dummy://
CPUS=${CPUS:-0-$(($(nproc --all) - 1))} FOREIGN=${FOREIGN:-25}
work=$(scratch)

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

# Clock ticks that all programs used on CPUS.
busy() {
  awk -v cpus="$CPUS" '
    BEGIN {n = split(cpus, part, ","); for (i = 1; i <= n; i++) {m = split(part[i], c, "-"); for (k = c[1]; k <= c[m]; k++) want["cpu" k] = 1}}
    $1 in want {sum += $2 + $3 + $4 + $7 + $8}
    END {print sum}' /proc/stat
}

# Without the memory and the processes of the tools around a program.
idle_peak=0 idle_tasks=0
measure_tools() { measured true && idle_peak=$(cat "$work/peak") idle_tasks=$(($(cat "$work/tasks") - 1)); }

# measured COMMAND..    writes $work/{out,err}, and sets `numbers`:
#   instructions cycles ms cpu-ms rss-KiB all-KiB foreign-% hash user-ms sys-ms tasks
# rss is the largest process, all is the memory of all processes, and tasks is the largest number of threads of all processes.
measured() {
  local before ticks start end code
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
    ticks=$(($(busy) - before)) end=$EPOCHREALTIME
    [ ! -e "$work/tasks" ] || break
    sleep 1
  done
  [ $code = 0 ] || return $code
  numbers=$(awk -v ticks="$ticks" -v real=$(((${end/./} - ${start/./}) / 10000)) -v cpus="$(taskset -c "$CPUS" nproc)" \
    -v rss="$(tail -1 "$work/rss")" -v peak="$(($(cat "$work/peak") - idle_peak))" -v hash="$(sha256sum <"$work/out" | cut -c1-12)" \
    -v tasks="$(($(cat "$work/tasks") - idle_tasks))" '
    {gsub(",", "")}
    /instructions:u/ {ins = $1}
    /cycles:u/ {cyc = $1}
    /elapsed/ {wall = 1000 * $1}
    /seconds user/ {user = 1000 * $1}
    /seconds sys/ {sys = 1000 * $1}
    END {
      cpu = user + sys
      other = 100 * (ticks - cpu / 10) / (real * cpus)
      if (other < 0) other = 0
      printf "%.0f %.0f %.2f %.1f %d %d %.1f %s %.1f %.1f %d\n", ins, cyc, wall, cpu, rss, peak / 1024, other, hash, user, sys, tasks
    }' "$work/counts")
}

# For awk. `list` has the places 1 to n.
median='
  function median(list, n,   i, k, t) {
    for (i = 2; i <= n; i++) {t = list[i]; for (k = i - 1; k > 0 && list[k] > t; k--) list[k + 1] = list[k]; list[k + 1] = t}
    return (list[int((n + 1) / 2)] + list[int(n / 2) + 1]) / 2
  }'
