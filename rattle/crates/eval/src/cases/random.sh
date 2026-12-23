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
  timeout -s KILL 2 "$nix" --eval --strict --readonly-mode --extra-experimental-features parse-toml-timestamps -E "$expression" 2>&1 | result > "$work/$seed.nix"
  if ! grep -q . "$work/$seed.nix"; then
    echo skipped
    return
  fi
  timeout -s KILL 60 "$bin" --eval --strict --readonly-mode --extra-experimental-features parse-toml-timestamps -E "$expression" 2>&1 | result > "$work/$seed.own"
  if cmp -s "$work/$seed.nix" "$work/$seed.own"; then
    echo equal
  else
    diff <(sed 's/ } { /\n{ /g' "$work/$seed.nix") <(sed 's/ } { /\n{ /g' "$work/$seed.own") | head -6
    echo "different: seed $seed"
  fi
}

# The value, or the message of the error without its traces and position.
# Only the program that prints an error turns its tabs into spaces.
result() {
  awk '
    /^(       )?error: / { message = 1; text = ""; sub(/^ */, "") }
    message && /^       at [^ ]*:[0-9]*:[0-9]*:/ { exit }
    message { sub(/^       /, ""); gsub(/[ \t]+/, " ") }
    /./ { sub(/[ \r]+$/, ""); text = text $0 "\n" }
    END { printf "%s", text }
  '
}
export -f compare result

seq "${4:-100}" | xargs -P 6 -I{} bash -c 'compare {}' 2> /dev/null > "$work/results"
grep -v '^\(equal\|skipped\)$' "$work/results" | head -60 || true
echo "$kind: seeds of $count: $(grep -c '^equal$' "$work/results") equal," \
  "$(grep -c '^different' "$work/results") different, $(grep -c '^skipped$' "$work/results") skipped"
! grep -q '^different' "$work/results"
