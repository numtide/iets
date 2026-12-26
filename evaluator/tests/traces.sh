#!/usr/bin/env bash
# traces.sh   records the errors of Nix for src/cases/traces.txt
#
# It reads the lines that start with `>`, so the file itself is good input:
#   traces.sh < src/cases/traces.txt > new.txt
# `> E` is an expression. `>> E` has `--show-trace`.
#
# NIX: `nix-instantiate` 2.36.0.
set -euo pipefail
NIX=${NIX:-/nix/store/2k0k60h2bzva1ic8smphmppq7d5fi5s3-nix-2.36.0/bin/nix-instantiate}
export NIX_CONF_DIR=/var/empty NIX_USER_CONF_FILES=/dev/null NIX_PATH= NO_COLOR=1

{ grep '^>' || true; } | while IFS= read -r line; do
  printf '%s\n' "$line"
  flags=()
  [[ $line != '>>'* ]] || flags=(--show-trace)
  ! "$NIX" --eval --strict --readonly-mode "${flags[@]}" -E "${line#*> }" 2>&1 >/dev/null </dev/null || echo "traces.sh: no error: $line" >&2
done
