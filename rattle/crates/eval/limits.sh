#!/usr/bin/env bash
# limits.sh BIN   checks that each full area ends the program with a text and exit 1
# With 8 GB of address space, the objects have 1 GB and the thunks have 512 MB, so a full heap is cheap.
set -uo pipefail
bin=$(realpath "$1")
code=0

run() {
  systemd-run --user --scope -q --expand-environment=no -p MemoryMax=6G -p MemorySwapMax=0 nice -n 15 timeout 60 \
    bash -c 'ulimit -v "$0"; exec "$@"' "$1" "$bin" --eval --strict -E "$2" 2>&1
}

# expect NAME LIMIT EXIT TEXT EXPRESSION   LIMIT is for `ulimit -v`
expect() {
  local got status
  got=$(run "$2" "$5")
  status=$?
  if [ "$status" = "$3" ] && [ "$got" = "$4" ]; then
    echo "$1: same"
  else
    echo "$1: DIFFERENT, exit $status, ${got:0:200}"
    code=1
  fi
}

full="error: evaluator heap is full"
numbers="builtins.genList (i: i)"
expect "small heap" 8000000 0 100000 "builtins.length ($numbers 100000)"
expect "one list over the guard" 8000000 1 "$full" "builtins.length ($numbers 1000000000)"
expect "many small thunks" 8000000 1 "$full" \
  "builtins.foldl' (n: x: n + builtins.length ($numbers 100000)) 0 ($numbers 10000)"
expect "lists that grow" 8000000 1 "$full" "builtins.length (builtins.foldl' (l: x: [ x ] ++ l) [ ] ($numbers 30000))"
expect "a text that doubles" 8000000 1 "$full" \
  "builtins.stringLength (builtins.foldl' (s: x: s + s) \"abcdefgh\" ($numbers 40))"
expect "large sets" 8000000 1 "$full" \
  "let set = n: builtins.listToAttrs (map (i: { name = \"n\${toString i}\"; value = n; }) ($numbers 1000)); in builtins.foldl' (n: x: n + builtins.length (builtins.attrNames (set x))) 0 ($numbers 100000)"
expect "names of a set that grows" 8000000 0 100000 \
  "builtins.length (builtins.attrNames (builtins.foldl' (set: i: if i / 2 * 2 == i then set // { \"n\${toString i}\" = i; } else { \"n\${toString i}\" = i; } // set) { } ($numbers 100000)))"
path='"/nix/store/${builtins.substring 0 32 (builtins.replaceStrings [ "e" ] [ "z" ] (builtins.hashString "sha1" (toString i)))}-x"'
expect "a text with many store paths" 8000000 0 60000 \
  "builtins.length (builtins.attrNames (builtins.getContext (builtins.toJSON (builtins.genList (i: builtins.appendContext \"\" { \${$path}.path = true; }) 60000))))"
exit $code
