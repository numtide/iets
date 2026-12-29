#!/usr/bin/env bash
# run.sh check BIN [NAME..]      runs each program NAME.nix with one thread and with the default, and compares all output with Nix
# run.sh record NIX [NAME..]     makes NAME.exp from Nix, with a line "~ N": the peak of its memory in MB
# run.sh compare BIN [NAME..]    prints time and memory of Nix and of BIN with one thread and with the default
# STATES=FILE gets a line "STATE garbage/WAY/NAME" for each run. The state `memory`: all output is right, but the peak is too high.
#
# Line 1 of a program is "# <what makes the garbage>". The limit is 1.3 times the peak of Nix with one thread. With several threads,
# it is the larger one of 1 GiB and 1.5 times the peak of Nix. Line 2 can be "# memory N": a program that needs much less than Nix may
# have only N MB with one thread. A higher limit needs a reason: "# memory N WHY". It is for several threads, too.
set -u
. "$(dirname "$0")/../lib.sh"
mode=$1; bin=$(full_path "$2"); shift 2
cd "$tests/garbage"
clean_env
needs NIXPKGS
export NIX_REMOTE=dummy:// NIX_PATH=nixpkgs=$NIXPKGS
time=$(type -P time)
flags="--eval --strict --json --readonly-mode"
# A build with a sanitizer, or one that checks the store, needs more memory.
if [ "$SLOWER" = 1 ] && [ -z "${OPTIONS:-}" ]; then has_limits=yes; else has_limits=; fi

# measured FILE NAME SETTING..    the output; FILE gets the seconds and the peak in KiB
measured() {
  local file=$1 name=$2; shift 2
  recorded "$time" -q -o "$file" -f '%e %M' timeout -s KILL $((60 * SLOWER)) env "$@" "$bin" $flags "./$name.nix"
}

peak() { awk 'END {printf "%d", $2 / 1024 + 0.5}' "$1"; }

check() {
  local way=$1 name=$2 dir state limit least reason nix; shift 2
  dir=$(scratch)
  measured "$dir/peak" "$name" "$@" >"$dir/got"
  unpack "$dir/got" "$dir/got"
  unpack "$name.exp" "$dir/want"
  state=$(state "$dir")
  [ "$(cat "$dir/want.code")" = 0 ] || state=test
  read -r limit reason < <(sed -n '2s/^# memory //p' "$name.nix")
  nix=$(sed -n 's/^~ //p' "$name.exp")
  : "${limit:=$((nix * 13 / 10))}"
  [ "$limit" -le $((nix * 13 / 10)) ] || [ -n "$reason" ] || state=test
  if [ "$way" != one ]; then
    for least in $((nix * 3 / 2)) 1024; do [ "$limit" -gt "$least" ] || limit=$least; done
  fi
  if [ "$state" = ok ] && [ -n "$has_limits" ] && [ "$(peak "$dir/peak")" -gt "$limit" ]; then state=memory; fi
  echo "$state garbage/$way/$name" >>"$STATES"
  [ "$state" != ok ] || return
  echo "--- $state $way/$name: $(peak "$dir/peak") MB, and the limit is $limit MB"
  differences "$dir"
}

if [ "$mode" = batch ]; then
  report=$(check "$@")
  # Other runs print at the same time.
  [ -z "$report" ] || echo "$report"
  exit
fi
[ $# != 0 ] || set -- $(ls -- *.nix | sed 's/\.nix$//')
case $mode in
record)
  for name; do
    measured "$SCRATCH/peak" "$name" >"$name.exp"
    echo "~ $(peak "$SCRATCH/peak")" >>"$name.exp"
  done
  echo "recorded $#"
  ;;
compare)
  # way PROGRAM NAME SETTING..
  way() { local bin=$1; shift; measured "$SCRATCH/peak" "$@" >/dev/null; printf '%8s %5d' "$(awk 'END {print $1}' "$SCRATCH/peak")" "$(peak "$SCRATCH/peak")"; }
  printf '%-22s %14s %14s %14s\n' "s, MB" Nix "one thread" default
  for name; do
    printf '%-22s %s %s %s\n' "$name" "$(way "$NIX_ORACLE" "$name")" "$(way "$bin" "$name" NIXEVAL_WORKERS=1)" "$(way "$bin" "$name")"
  done
  ;;
check)
  export STATES=${STATES:-$SCRATCH/states}
  : >"$STATES"
  for name; do echo "one $name NIXEVAL_WORKERS=1"; echo "default $name"; done | xargs -P "${JOBS_GARBAGE:-2}" -L 1 "$tests/garbage/run.sh" batch "$bin"
  verdict garbage $(($# * 2))
  ;;
esac
