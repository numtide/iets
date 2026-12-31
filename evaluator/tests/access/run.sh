#!/usr/bin/env bash
# run.sh PACKAGE [ROW..]    what an expression, a repository or a flake can read or start, against Nix 2.36.0
#
# PACKAGE is a Nix with the evaluator. Each of both works in a small machine of its own (bubblewrap): its store, its home, its network.
# MODES='impure restrict store restrict-uri path git repl' are the ways to evaluate a row of rows.py. In `store`, the folder that
# restricted mode allows is a store path.
# THREADS=NUMBER of the evaluator
# ACCESS=FOLDER (default $OUT/access) gets the machines and the answers.
# STATES=FILE gets "STATE access/MODE/ROW": ok; more: Nix gives an error or keeps a secret, and PACKAGE does not; name: an error shows
# the store path of a file where Nix shows its place in the repository; value: another difference; off: Nix itself answered, and the
# evaluator did not. The file `known` has the good ones that are not ok.
set -u
. "$(dirname "$0")/../lib.sh"
[ $# != 0 ] || { sed -n '2,11s/^# //p' "$0"; exit 2; }
package=$(readlink -f "$1"); shift
here=$tests/access
OUT=${OUT:-$tests/../.build}
ACCESS=$(realpath -m "${ACCESS:-$OUT/access}")
STATES=${STATES:-$ACCESS/states}
MODES=${MODES:-impure restrict store restrict-uri path git repl}
real=$(dirname "$NIX_ORACLE")
needs NIXPKGS
[ ! -e "$ACCESS" ] || { chmod -R u+w "$ACCESS"; rm -rf "$ACCESS"; }
mkdir -p "$ACCESS"
tools=$("$real/nix-build" "$here/tools.nix" --argstr nixpkgs "$NIXPKGS" -o "$ACCESS/tools") || exit 2

# machine NAME PROGRAMS COMMAND..
machine() {
  local at=$ACCESS/$1 programs=$2 path; shift 2
  local arguments=(--unshare-all --die-with-parent --hostname access --proc /proc --dev /dev --tmpfs /tmp
    --bind "$at/store" /nix/store --bind "$at/var" /nix/var --bind "$at/work" /work --ro-bind "$here" /access
    --symlink "$tools/bin/bash" /bin/sh --symlink "$tools/bin/env" /usr/bin/env)
  while read -r path; do arguments+=(--ro-bind "$path" "$path"); done <"$at/paths"
  "$tools/bin/bwrap" "${arguments[@]}" --chdir /work --clearenv --setenv PATH "$programs:$tools/bin" --setenv REAL "$real" \
    --setenv HOME /work/home --setenv TMPDIR /tmp --setenv NIX_CONF_DIR /work/etc --setenv NIX_PATH nixpkgs=/work/nixpkgs \
    --setenv TERM dumb --setenv TZ UTC --setenv LC_ALL C.UTF-8 --setenv _NIX_EVAL_CORE_LOG /work/core.log --setenv _NIX_EVAL_CORE_THREADS "${THREADS:-}" "$@"
}

# answers NAME PROGRAMS [ROW..]
answers() {
  local at=$ACCESS/$1 name=$1 programs=$2; shift 2
  mkdir -p "$at"/{store,var/nix,work/{etc,home,nixpkgs/lib}}
  "$real/nix-store" -qR "$real/.." "$programs/.." "$tools" | sort -u >"$at/paths"
  printf '%s = %s\n' experimental-features "nix-command flakes fetch-closure" build-users-group "" substituters "" sandbox false \
    flake-registry /work/etc/registry.json connect-timeout 1 download-attempts 1 >"$at/work/etc/nix.conf"
  echo '{"version":2,"flakes":[{"from":{"type":"indirect","id":"otherflake"},"to":{"type":"path","path":"/work/case/out/fl"}}]}' >"$at/work/etc/registry.json"
  echo '{ }' >"$at/work/nixpkgs/lib/default.nix"
  printf '[user]\n\tname = Access\n\temail = access@example.org\n[init]\n\tdefaultBranch = main\n' >"$at/work/home/.gitconfig"
  machine "$name" "$programs" python3 -B /access/inside.py "$MODES" /work/answers.json "$@" >"$at/inside.txt" 2>&1 || { tail -5 "$at/inside.txt"; return 1; }
  [ $# != 0 ] || machine "$name" "$programs" bash /access/repositories.sh >"$at/work/repositories.txt" 2>"$at/repositories.err"
}

answers nix "$real" "$@" & first=$!
answers core "$package/bin" "$@"; code=$?
wait $first && [ $code = 0 ] || exit 2
"$tools/bin/python3" -B "$here/compare.py" "$ACCESS/nix/work" "$ACCESS/core/work" "$STATES" "$here/known"
