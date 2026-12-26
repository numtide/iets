#!/usr/bin/env bash
# front.sh BIN MODE   compares the front end with Nix. BIN is the program `frontprobe`.
#
#   suite              the parse-okay and parse-fail tests of Nix
#   trees [EVERY]      the text of `--parse` for each .nix file of nixpkgs, or for one of EVERY files
#   agree              the parts of the front end with each other, for each .nix file of nixpkgs
#   fuzz SEED COUNT [--pipes]    changed files of nixpkgs and changed cases, also with `agree`
#   record             reads expressions, one on each line, and prints them with the answers of Nix, for src/cases/front.txt
#
# NIX: `nix-instantiate` 2.36.0. NIX_SOURCE: its source tree. NIXPKGS: the files. THREADS: 6.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
export bin NIX NIX_GLOBALS EXTRA
bin=$(realpath "$1") mode=$2
shift 2
NIX=${NIX:-/nix/store/2k0k60h2bzva1ic8smphmppq7d5fi5s3-nix-2.36.0/bin/nix-instantiate}
NIX_SOURCE=${NIX_SOURCE:-/nix/store/9dh9dsi2scbkmjylx00wh93si6jz8jdi-source}
work=${OUT:-$here/../../.build}/front
mkdir -p "$work"
NIX_GLOBALS=$work/globals EXTRA=

nixpkgs_files() {
  find "${NIXPKGS:-$(cat "${RATTLE_HOME:-$HOME/tmp/rattle}/base/nixpkgs-path")}" -name '*.nix' -type f "$@" | sort
}

parallel() { nice -n 15 xargs -d '\n' -P "${THREADS:-6}" -n "$1" bash -c "$2" -; }

find_globals() {
  "$NIX" --eval --raw -E 'toString (map (name: "${name} __${name}") (builtins.attrNames builtins))' | tr ' ' '\n' |
    parallel 10 'for name; do ! "$NIX" --parse -E "$name" > /dev/null 2>&1 || echo "$name"; done' | sort > "$NIX_GLOBALS"
}
[ -s "$NIX_GLOBALS" ] || find_globals

# Gives A.out for each A.nix.
ask() { parallel 100 'for name; do "$NIX" $EXTRA --parse "$name" > "${name%.nix}.out" 2>&1 || true; done'; }

suite() {
  mkdir -p "$work/suite"
  install -m 644 "$NIX_SOURCE"/tests/functional/lang/parse-{okay,fail}-*.nix "$work/suite/"
  printf '%s\n' "$work"/suite/*.nix | ask
  "$bin" compare "$work"/suite/*.nix
}

trees() {
  nixpkgs_files | awk "NR % ${1:-1} == 0" | parallel 200 '
    same() { [ "$("$NIX" --parse "$@" 2>&1 | b2sum)" = "$("$bin" show "$@" 2>&1 | b2sum)" ]; }
    if same "$@"; then echo "$# same"; else for file; do same "$file" || echo "1 different: $file"; done; fi' |
    awk '/different/ { print; bad++; next } { good += $1 } END { print good + 0, "same trees,", bad + 0, "different"; exit bad > 0 }'
}

fuzz() {
  local folder=$work/fuzz.$1 last=$(($2 - 1))
  mkdir -p "$folder/cases"
  [ -z "${3:-}" ] || EXTRA="--extra-experimental-features pipe-operators"
  awk -v folder="$folder/cases" '/^> / { file = folder "/" NR ".nix"; printf "%s", substr($0, 3) > file; close(file) }' \
    "$here/src/cases/front.txt"
  { nixpkgs_files -size -3k | awk 'NR % 31 == 0'; printf '%s\n' "$folder"/cases/*.nix; } |
    xargs "$bin" change "$1" "$2" "$folder"
  seq -f "$folder/%.0f.nix" 0 "$last" | ask
  seq -f "$folder/%.0f.nix" 0 "$last" | xargs -n 1000 "$bin" ${3:-} compare | grep -v '^0 of' || true
  seq -f "$folder/%.0f.nix" 0 "$last" | xargs -n 1000 "$bin" ${3:-} agree | grep -v "too hard for" || true
}

record() {
  local line name=$work/case
  while IFS= read -r line; do
    printf '%s' "$line" > "$name.nix"
    "$NIX" --parse "$name.nix" > "$name.out" 2>&1 || true
    printf '> %s\n' "$line"
    "$bin" answer "$name.out" | sed "s|$work|/x/y|g; s/^/  /"
  done
}

case $mode in
  suite | trees | fuzz | record) "$mode" "$@" ;;
  agree) nixpkgs_files | xargs -n 5000 "$bin" agree ;;
  *) sed -n '/^# front.sh/,/^set/s/^# \{0,1\}//p' "$0" >&2; exit 2 ;;
esac
