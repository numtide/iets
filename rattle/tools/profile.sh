#!/usr/bin/env bash
# profile.sh FILE    makes a profile of nixeval_cli, for `build.sh o3 nixeval_cli -- --profile FILE`
#
# It builds the program two times with the counting compiler, and runs both on training/*.nix. The first one gives the calls that
# occur often. They change what the compiler inlines, so the second one counts the blocks. See README.md.
set -euo pipefail
[ $# = 1 ] || { sed -n 2p "$0" >&2; exit 2; }
file=$(realpath "$1")
cd "$(dirname "$0")/.."
RATTLE_HOME=${RATTLE_HOME:-$HOME/tmp/rattle}
COUNTING=${COUNTING:-$RATTLE_HOME/probes/counting-tree/build/counting/rattle}
COUNTS=${COUNTS:-$RATTLE_HOME/ref/rusty-rattle/tools/profile}
export NIX_PATH=nixpkgs=${NIXPKGS:-$(cat "$RATTLE_HOME/base/nixpkgs-path")} NIX_REMOTE=dummy://
export OUT=${OUT:-$PWD/.build}/profile LIST
mkdir -p "$OUT"
LIST=$OUT/crates.list
sed "s|^nixeval_cli .*|& +c=$COUNTS/counters.c|" crates.list >"$LIST"

# count NAME [OPTION]..    builds $OUT/NAME, and writes the counts of its runs
count() {
  local program=$OUT/$1 where training; shift
  RATTLE=$COUNTING tools/build.sh o3 nixeval_cli -- "$@" >"$program.txt" 2>&1 || { tail "$program.txt" >&2; exit 1; }
  mv "$OUT/nixeval_cli.o3" "$program"
  rm -f "$program".*.counts
  where=$(python3 "$COUNTS/counts.py" where "$program")
  for training in tools/training/*.nix; do
    COUNTERS="$where $program.$(basename "$training" .nix).counts" \
      nice -n 15 "$program" --eval --readonly-mode --strict --check helpers "$training" >>"$program.txt"
  done
}

count calls
{ echo "p nixeval_cli"; python3 "$COUNTS/counts.py" calls "$OUT"/calls{,.*.counts}; } >"$OUT/calls.profile"
count functions --profile "$OUT/calls.profile"
python3 "$COUNTS/counts.py" functions "$OUT"/functions{,.*.counts} | cat "$OUT/calls.profile" - >"$file"
echo "$file: $(grep -c '^c' "$file") calls, $(grep -c '^f' "$file") functions"
