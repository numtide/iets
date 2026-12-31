#!/usr/bin/env bash
# limits.sh BIN   checks that each full area ends the program with a text and exit 1, but only if nothing in it is free
# With 8 GB of address space, the objects have 1 GB and the thunks have 512 MB, so a full heap is cheap.
# It also checks that the evaluator works with a small address space, and without helper threads.
# ROOM=6G: the memory for each program   SLICE=NAME: the systemd slice for them
set -uo pipefail
bin=$(realpath "$1")
code=0

run() {
  systemd-run --user --scope -q --expand-environment=no ${SLICE:+--slice="$SLICE"} \
    -p TasksMax="${threads:-100}" -p MemoryMax="${ROOM:-6G}" -p MemorySwapMax=0 nice -n 15 timeout 60 \
    bash -c 'ulimit -v "$0"; exec "$@"' "$1" "$bin" --eval --strict -E "$2" 2>&1
}

# expect NAME LIMIT EXIT TEXT EXPRESSION   LIMIT is for `ulimit -v`, and $threads is the limit for processes and threads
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
expect "many live lists" 8000000 1 "$full" "builtins.deepSeq (builtins.genList (i: $numbers 1000) 1000000) 1"
expect "many live functions" 8000000 1 "$full" "builtins.deepSeq (builtins.genList (i: x: i) 100000000) 1"
expect "many small thunks" 8000000 0 1000000000 \
  "builtins.foldl' (n: x: n + builtins.length ($numbers 100000)) 0 ($numbers 10000)"
expect "a list that grows" 8000000 0 30000 "builtins.length (builtins.foldl' (l: x: [ x ] ++ l) [ ] ($numbers 30000))"
expect "many joined lists" 8000000 0 2000000000 \
  "let list = $numbers 100000; in builtins.foldl' (n: x: n + builtins.length (list ++ list)) 0 ($numbers 10000)"
expect "a text that doubles" 8000000 1 "$full" \
  "builtins.stringLength (builtins.foldl' (s: x: s + s) \"abcdefgh\" ($numbers 40))"
expect "large sets" 8000000 0 100000000 \
  "let set = n: builtins.listToAttrs (map (i: { name = \"n\${toString i}\"; value = n; }) ($numbers 1000)); in builtins.foldl' (n: x: n + builtins.length (builtins.attrNames (set x))) 0 ($numbers 100000)"
names="builtins.length (builtins.attrNames (builtins.foldl' (set: i: if i / 2 * 2 == i then set // { \"n\${toString i}\" = i; } else { \"n\${toString i}\" = i; } // set) { } ($numbers 100000)))"
expect "names of a set that grows" 8000000 0 100000 "$names"
path='"/nix/store/${builtins.substring 0 32 (builtins.replaceStrings [ "e" ] [ "z" ] (builtins.hashString "sha1" (toString i)))}-x"'
expect "a text with many store paths" 8000000 0 60000 \
  "builtins.length (builtins.attrNames (builtins.getContext (builtins.toJSON (builtins.genList (i: builtins.appendContext \"\" { \${$path}.path = true; }) 60000))))"
for limit in 3000000 4000000 5000000 6000000; do
  expect "$limit KB of address space" $limit 0 1000000 "builtins.length (builtins.fromJSON (builtins.toJSON ($numbers 1000000)))"
  expect "a full heap in $limit KB" $limit 1 "$full" "builtins.length ($numbers 1000000000)"
done
for limit in 12000000 50000000; do
  expect "$limit KB of address space" $limit 0 100000 "builtins.length ($numbers 100000)"
done
# `timeout` is one of them.
large=$(mktemp --suffix=.nix) bad=$(mktemp --suffix=.nix)
{ echo '{ a = 1; b = ['; yes '(x: x)' | head -20000; echo ']; }'; } > "$large"
sed 's/; }$/; c = nobody; }/' "$large" > "$bad"
threads=3 expect "no helper threads" unlimited 0 1 "(import $large).a"
threads=3 expect "an error without helper threads" unlimited 1 "error:
       … while selecting an attribute
         at «string»:1:2:
            1| (import $bad).a
             |  ^

       … while calling the 'import' builtin
         at «string»:1:2:
            1| (import $bad).a
             |  ^

       error: undefined variable 'nobody'
       at $bad:20002:8:
        20001| (x: x)
        20002| ]; c = nobody; }
             |        ^
        20003|" "(import $bad).a"
# The tables of the compiler have no limit of their own, and the library of Rust says something before the last line.
printf '{ a = %.0s' {1..300000} > "$large"
got=$(run 2300000 "import $large"; echo "exit $?")
case $got in
  *$'\n'"error: the system gives no more memory"$'\nexit 1') echo "no more memory: same" ;;
  *) echo "no more memory: DIFFERENT, ${got: -200}"; code=1 ;;
esac
threads=2 expect "no thread at all" unlimited 1 \
  "error: cannot start a thread: Resource temporarily unavailable (os error 11)" "1"
rm -f "$large" "$bad"
expect "the same with half of the space" 4000000 0 100000 "$names"
exit $code
