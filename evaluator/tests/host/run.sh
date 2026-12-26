#!/usr/bin/env bash
# run.sh LIBRARY [PART..]    the evaluator behind eval_core.h, in a small program with the libraries of Nix 2.36.0
# LIBRARY is libnixcore.a (cargo build --release -p embed).
# The parts: open again stop dead full-tables fork questions memory unwritten changes pipes (modes of host.cc), `processors`: which ones of qemu are new
# enough, `language` and `workloads` of quick.sh, and `ahead`: the table of ../ahead with a new store for each program.
# HOST=FOLDER (default $OUT/host) gets the program and the output of each part. ONE_PROCESSOR=yes gives each process only one.
set -u
. "$(dirname "$0")/../lib.sh"
needs NIXPKGS
library=$(readlink -f "$1"); shift
OUT=${OUT:-$tests/../.build}
HOST=${HOST:-$OUT/host}
mkdir -p "$HOST"
HOST=$(readlink -f "$HOST")
[ $# -gt 0 ] || set -- open processors again stop dead full-tables fork questions memory unwritten changes pipes language workloads ahead
clean_env
export HOME=$SCRATCH/home SLOWER
mkdir -p "$HOME"

"$tests/host/build.sh" "$library" "$HOST/host" >"$HOST/build.txt" 2>&1 || { grep -E 'error|undefined' "$HOST/build.txt" | head -20; exit 2; }
# On one processor, the evaluator checks each file before it goes on, and its threads and those of Nix never run together.
processors=
[ -z "${ONE_PROCESSOR:-}" ] || processors=$(taskset -cp $$ | sed 's/.*: //' | tr , '\n' |
  while IFS=- read -r first last; do seq "$first" "${last:-$first}"; done | paste -sd' ')
take_one() { local all=($*); [ $# = 0 ] || taskset -cp "${all[RANDOM % $#]}" $BASHPID >/dev/null; }
cat >"$HOST/nix-instantiate" <<END
#!/usr/bin/env bash
export _NIX_EVAL_CORE_LOG="$HOST/log"
$(declare -f take_one)
take_one $processors
exec -a nix-instantiate "$HOST/host" eval "\$@"
END
chmod +x "$HOST/nix-instantiate"
cat >"$HOST/file.nix" <<'END'
{
  a = map (i: { x = i; }) (builtins.genList (i: i) 1000);
  b = builtins.foldl' (a: b: a + b) 0 (map (i: builtins.foldl' (a: b: a + b) i (builtins.genList (x: x) 1000)) (builtins.genList (i: i) 1000));
  c = (derivation { name = "c"; system = "s"; builder = "/b"; }).drvPath;
}
END

mode() {
  # Nix looks at a signal only at some places, so it needs a hard end.
  (take_one $processors; NIX_REMOTE=$(scratch) exec timeout -s KILL $((300 * SLOWER)) "$HOST/host" "$@" 2>&1)
}

# suites LEAST PART..    parts of quick.sh, and a proof that the evaluator did the work: LEAST of its reports are in the log
suites() {
  local least=$1 code found; shift
  rm -f "$HOST/log"
  PARTS=$* KNOWN=$tests/host/known QUICK=$HOST/quick "$tests/quick.sh" "$HOST/nix-instantiate"; code=$?
  found=$(grep -c ' core-crossed [1-9]' "$HOST/log")
  echo "the evaluator worked $found times, and gave its work back $(grep -c '^again' "$HOST/log") times"
  [ "$found" -ge "$least" ] && return $code
}

table() {
  local code found
  rm -f "$HOST/log"
  STORE=yes WAYS="2 8" "$(python_path)" "$tests/ahead/table.py" check "$HOST/nix-instantiate"; code=$?
  found=$(grep -c ' core-crossed [1-9]' "$HOST/log")
  [ "$found" -ge 10000 ] || { echo "the evaluator worked only $found times"; return 2; }
  return $code
}

# The evaluator says no before it runs an instruction that is not there. OLD=yes: the library is a build for x86-64-v2.
processors() {
  local qemu cpu want got code=0 good=(Haswell) old
  # Without BMI1 or LZCNT, the C library fails first.
  old=(Nehalem SandyBridge Haswell,-{avx2,bmi2,f16c,fma,movbe})
  [ -z "${OLD:-}" ] || { good=(Nehalem Haswell); old=(Conroe Nehalem,-popcnt); }
  qemu=$("$(dirname "$NIX_ORACLE")/nix-build" "$NIXPKGS" -A qemu-user --no-out-link)/bin/qemu-x86_64 || return
  for cpu in "${good[@]}" "${old[@]}"; do
    case " ${good[*]} " in *" $cpu "*) want='good' ;; *) want='this processor is too old: *' ;; esac
    got=$(NIX_REMOTE=$(scratch) timeout -s KILL $((60 * SLOWER)) "$qemu" -cpu "$cpu" "$HOST/host" processor 2>&1 |
      grep -v "^$(basename "$qemu"): warning: TCG")
    [[ $got = $want ]] || code=1
    echo "$cpu: $got"
  done
  return $code
}

bad=0
for part; do
  case $part in
    language) suites 650 lang-nix semantics ;;
    workloads) suites 11 workloads ;;
    ahead) table ;;
    processors) processors ;;
    again | fork) mode "$part" "$HOST/file.nix" ;;
    *) mode "$part" ;;
  esac >"$HOST/$part.txt"; code=$?
  [ $code = 0 ] || bad=1
  printf '%-10s %-5s %s\n' "$part" "$([ $code = 0 ] && echo good || echo BAD)" "$(grep -v 'details are in' "$HOST/$part.txt" | tail -1)"
  [ $code = 0 ] || head -20 "$HOST/$part.txt" | cut -c1-300
done
exit $bad
