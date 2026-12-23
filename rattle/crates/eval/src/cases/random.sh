#!/usr/bin/env bash
# random.sh NIX_INSTANTIATE BIN KIND [SEEDS] [COUNT]   compares both on the random input of random.nix
set -euo pipefail
export nix=$1 bin=$2 kind=$3 count=${5:-50}
export NIX_CONF_DIR=/var/empty NIX_USER_CONF_FILES=/dev/null NIX_PATH= NO_COLOR=1
here=$(realpath "$(dirname "$0")")
work=$(mktemp -d)
export here work
trap 'rm -rf "$work"' EXIT

compare() {
  local seed=$1 expression
  expression="import $here/random.nix { kind = \"$kind\"; seed = ${seed}000; count = $count; }"
  # Nix needs exponential time for some regular expressions, and it takes no other signal then.
  if ! timeout -s KILL 2 "$nix" --eval --strict --readonly-mode -E "$expression" > "$work/$seed.nix" 2>&1; then
    grep -q . "$work/$seed.nix" && head -5 "$work/$seed.nix"
    echo skipped
    return
  fi
  timeout -s KILL 60 "$bin" --eval --strict --readonly-mode -E "$expression" > "$work/$seed.own" 2>&1 || true
  if cmp -s "$work/$seed.nix" "$work/$seed.own"; then
    echo equal
  else
    diff <(sed 's/ } { /\n{ /g' "$work/$seed.nix") <(sed 's/ } { /\n{ /g' "$work/$seed.own") | head -6
    echo "different: seed $seed"
  fi
}
export -f compare

seq "${4:-100}" | xargs -P 6 -I{} bash -c 'compare {}' 2> /dev/null > "$work/results"
grep -v '^\(equal\|skipped\)$' "$work/results" | head -60 || true
echo "$kind: seeds of $count: $(grep -c '^equal$' "$work/results") equal," \
  "$(grep -c '^different' "$work/results") different, $(grep -c '^skipped$' "$work/results") skipped"
! grep -q '^different' "$work/results"
