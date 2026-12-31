#!/usr/bin/env bash
# names.sh BIN    the numbers of all names and files are those of one thread, with 2 and 8 threads and with collections
#
# Nix gives a number to a name when it first meets it, and this order decides which of two errors comes. `NIXEVAL_NAMES=FILE` writes the
# names in this order. After a new start the program writes them again, so such a run proves nothing and is bad.
set -u
. "$(dirname "$0")/lib.sh"
needs NIXPKGS
bin=$(full_path "$1")
clean_env
programs=(
  "$tests/ways/messages-of-helpers.nix"
  "let
    inherit (builtins) foldl' genList listToAttrs;
    work = i: foldl' (a: b: a + b) i (genList (x: x) 300);
    set = n: listToAttrs (genList (i: { name = \"k\${toString i}\"; value = { \"\${n}-\${toString (work i)}\" = i; }; }) 40);
  in genList (n: set \"a\${toString n}\" == set \"a\${toString n}\") 200"
  "(import $NIXPKGS { system = \"x86_64-linux\"; overlays = [ ]; config = { }; }).firefox.drvPath"
  "let p = import $NIXPKGS { system = \"x86_64-linux\"; overlays = [ ]; config = { }; }; in map (n: (builtins.tryEval p.python3Packages.\${n}.name or 1).success) (builtins.attrNames p.python3Packages)"
)
ways=("NIXEVAL_WORKERS=2" "NIXEVAL_WORKERS=8" "NIXEVAL_WORKERS=8 NIXEVAL_START=0 NIXEVAL_BATCH=1" "NIXEVAL_WORKERS=8 NIXEVAL_START=0 NIXEVAL_BATCH=1 NIXEVAL_COLLECT_STRESS=5000")
bad=0 runs=0
names() { env $1 NIXEVAL_COUNTS="$SCRATCH/counts" NIXEVAL_NAMES="$SCRATCH/$2" "$bin" --eval --strict --option allow-import-from-derivation false -E "$program" >/dev/null 2>&1; }
for program in "${programs[@]}"; do
  [ ! -f "$program" ] || program="import $program"
  names NIXEVAL_WORKERS=1 want
  [ "$(wc -l <"$SCRATCH/want")" -gt 100 ] || { echo "no names: $program"; exit 2; }
  for way in "${ways[@]}"; do
    rm -f "$SCRATCH/counts" "$SCRATCH/got"
    names "$way" got
    runs=$((runs + 1))
    grep -q '^tasks [1-9]' "$SCRATCH/counts" || { echo "$way: no helper worked"; exit 2; }
    if grep '^again' "$SCRATCH/counts" || ! cmp "$SCRATCH/want" "$SCRATCH/got"; then echo "$way: other names in ${program:0:80}"; bad=$((bad + 1)); fi
  done
done
echo "names: $runs runs, $bad bad"
[ $bad = 0 ]
