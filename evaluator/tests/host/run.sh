#!/usr/bin/env bash
# run.sh LIBRARY [PART..]    the evaluator behind eval_core.h, in a small program with the libraries of Nix 2.36.0
# LIBRARY is libnixcore.a (cargo build --release -p embed).
# The parts are in the list below. `language` and `workloads` are suites of quick.sh, `ahead` is the table of ../ahead with a new store for
# each program, and `processors` tells which ones of qemu are new enough. The others are functions here, or modes of host.cc.
# HOST=FOLDER (default $OUT/host) gets the program and the output of each part. ONE_PROCESSOR=yes gives each process only one.
set -u
. "$(dirname "$0")/../lib.sh"
needs NIXPKGS
library=$(readlink -f "$1"); shift
OUT=${OUT:-$tests/../.build}
HOST=${HOST:-$OUT/host}
mkdir -p "$HOST"
HOST=$(readlink -f "$HOST")
parts=(
  open processors again stop fork ends
  dead full-tables full-native small short-memory
  questions
  after-error many-errors abort missing-argument session ignored
  memory unwritten changes pipes stored
  numbers answers collections away
  language workloads ahead
)
[ $# -gt 0 ] || set -- "${parts[@]}"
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
  (take_one $processors; NIX_REMOTE=$(scratch) exec timeout -s KILL $((${MOST:-300} * SLOWER)) "$HOST/host" "$@" 2>&1)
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
  [ "$(uname -m)" = x86_64 ] || { echo "only for x86-64"; return; }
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

# Many pairs of a comparison read a file of the store. Only the main thread can ask for its references, and it must do so for the helpers.
stored() {
  local file got again worked
  file=$(grep -rlE -m1 '(^|[^0-9a-z])[0-9a-df-np-su-z]{32}' "$NIXPKGS/pkgs/build-support" | sort | head -1)
  [ -n "$file" ] || { echo "no text with a hash"; return 3; }
  # The order of names from the first file is known: Nix made them before a helper worked.
  cat >"$HOST/stored.nix" <<END
builtins.seq (builtins.deepSeq (builtins.genList (i: builtins.stringLength (toString i)) 1000) 0) (import ./stored-late.nix)
END
  cat >"$HOST/stored-late.nix" <<END
let size = i: builtins.stringLength (builtins.readFile $file) + i;
in { late1 = size 1; late2 = size 2; late3 = size 3; } == { late1 = size 1; late2 = size 2; late3 = size 3; }
END
  : >"$HOST/log"
  got=$(NIX_REMOTE=$(scratch) BRIDGE_THREADS=4 "$HOST/nix-instantiate" --eval "$HOST/stored.nix" 2>&1)
  again=$(grep -c '^again' "$HOST/log") worked=$(grep -c ' core-crossed [1-9]' "$HOST/log")
  echo "$got, new starts: $again, the evaluator worked $worked times"
  [ "$got $again $worked" = "true 0 1" ]
}

# Random programs in sessions of 30 files, with the errors of some between them
sessions() {
  local folder
  folder=$(scratch)
  mkdir "$folder/programs"
  local -x NIX_CONFIG="max-call-depth = 1000"
  NIX_REMOTE=dummy:// "$(python_path)" "$tests/host/programs.py" "$folder/programs" "${SEED:-1}" 2000 || return 2
  BRIDGE_THREADS=8 mode session "$folder/programs" 30
}

# After 32 errors a session has one thread, but it has values of helpers that nobody has used yet.
many_errors() {
  local folder i
  folder=$(scratch)
  mkdir "$folder/programs"
  cat >"$folder/shared.nix" <<'END'
let
  inherit (builtins) foldl' genList trace;
  work = i: foldl' (a: b: a + b) i (genList (x: x * i) 2000);
in {
  sets = genList (i: if work i < 0 then { } else { value = i; other = work; }) 300;
  loud = genList (i: trace "loud ${toString i}" (work i)) 300;
  objects = genList (i: if work i < 0 then "" else derivation { name = "d${toString i}"; system = "s"; builder = "/b"; }) 100;
}
END
  cd "$folder/programs" || return
  for i in {10..49}; do
    cat >"$i.nix" <<END
let work = i: builtins.foldl' (a: b: a + b) i (builtins.genList (x: x * i) 1000); s = import ../shared.nix; in
builtins.deepSeq ([ (builtins.foldl' (a: b: a + b) 0 (builtins.genList (x: x) 200000) + { }) ] ++ s.sets ++ s.loud ++ s.objects ++ builtins.genList work 300) $i
END
  done
  cat >50.nix <<'END'
let s = import ../shared.nix; use = set: let r = with set; value + 1; in r * 2; in builtins.foldl' (sum: set: (if "n${toString sum}" == "n" then 0 else sum) + (use set)) 0 s.sets
END
  cat >51.nix <<'END'
let
  s = import ../shared.nix;
  deep = n: if n == 0 then 0 else (with builtins.elemAt s.sets n; if value == n then 1 else throw "wrong") + deep (n - 1);
in deep 299
END
  echo "builtins.foldl' (a: b: a + b) 0 (import ../shared.nix).loud" >52.nix
  echo 'map (d: "${d}") (import ../shared.nix).objects' >53.nix
  BRIDGE_THREADS=8 mode session "$folder/programs" 1000
}

# The search for "did you mean" is a large second pass. If it writes over what helpers made, about one of 7 runs gives another error.
missing_argument() {
  local want got i bad=0
  cat >"$HOST/missing.nix" <<END
with import $NIXPKGS { system = "x86_64-linux"; config = { }; overlays = [ ]; };
callPackage ({ stdenv, foo }: foo) { }
END
  want=$(NIX_REMOTE=dummy:// "$NIX_ORACLE" --eval "$HOST/missing.nix" 2>&1)
  [[ $want = *"did you mean"* ]] || { echo "Nix gives another error: $want"; return 2; }
  : >"$HOST/log"
  for ((i = 0; i < 40; i++)); do
    got=$(NIX_REMOTE=dummy:// BRIDGE_THREADS=8 "$HOST/nix-instantiate" --eval "$HOST/missing.nix" 2>&1)
    [ "$got" = "$want" ] || { bad=$((bad + 1)); echo "$got" | tail -7; }
  done
  echo "$bad of 40 runs have another error, the evaluator worked $(grep -c ' core-crossed [1-9]' "$HOST/log") times"
  [ $bad = 0 ] && [ "$(grep -c ' core-crossed [1-9]' "$HOST/log")" = 40 ]
}

numbers() {
  local stress
  for stress in 1 3; do _NIX_EVAL_CORE_STRESS=$stress BRIDGE_THREADS=1 mode numbers || return; done
}

# A thread of the evaluator ends: the main thread, then a helper
aborts() {
  local i work="work = i: builtins.foldl' (a: b: a + b) i (builtins.genList (x: x) 1000)"
  local MOST=20 file=$HOST/one.nix
  local list="let $work; in builtins.deepSeq (builtins.genList (i: if i == 900 then builtins.readFile $file else work i) 1000) 1"
  echo 1 >"$file"
  mode abort "import $file" /one.nix && mode abort "$list" /one.nix || return
  # The main thread waits for the helper only if no collection takes its value away, and not in each run.
  for i in {1..5}; do _NIX_EVAL_CORE_STRESS=0 BRIDGE_THREADS=8 mode abort "$list" /one.nix || return; done
  mode late "import $file" /one.nix || return
  # A helper has a value that the main thread asked for.
  mode late "let $work;
    many = builtins.length (builtins.filter (x: x > 5) (map work (builtins.genList (i: i) 2000)));
    value = i: { name = \"a\${toString i}\"; value = if i == 30 then builtins.readFile $file else work i; };
    set = builtins.listToAttrs (builtins.genList value 40); in builtins.seq many (set == set // { z = 1; } || set // { z = 1; } == set // { z = 1; })" /one.nix
}

bad=0
for part; do
  case $part in
    missing-argument) missing_argument ;;
    session) sessions ;;
    many-errors) many_errors ;;
    stored) stored ;;
    language) suites 650 lang-nix semantics ;;
    workloads) suites 11 workloads ;;
    ahead) table ;;
    processors) processors ;;
    again | fork | ends) mode "$part" "$HOST/file.nix" ;;
    after-error) BRIDGE_THREADS=4 mode "$part" ;;
    answers) _NIX_EVAL_CORE_STRESS=1 BRIDGE_THREADS=4 mode "$part" ;;
    numbers) numbers ;;
    away) BRIDGE_THREADS=8 mode "$part" ;;
    # A collection at each place would change what these two look at.
    ignored) _NIX_EVAL_CORE_STRESS=0 BRIDGE_THREADS=8 mode "$part" ;;
    full-tables | full-native) (for threads in 1 8; do BRIDGE_THREADS=$threads mode "$part" || exit; done) ;;
    small | short-memory)
      (for threads in 1 8; do _NIX_EVAL_CORE_STRESS=0 BRIDGE_THREADS=$threads mode "$part" || exit; done) ;;
    abort) aborts ;;
    *) mode "$part" ;;
  esac >"$HOST/$part.txt"; code=$?
  [ $code = 0 ] || bad=1
  printf '%-10s %-5s %s\n' "$part" "$([ $code = 0 ] && echo good || echo BAD)" "$(grep -v 'details are in' "$HOST/$part.txt" | tail -1)"
  [ $code = 0 ] || head -20 "$HOST/$part.txt" | cut -c1-300
done
exit $bad
