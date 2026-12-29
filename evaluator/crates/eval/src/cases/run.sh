#!/usr/bin/env bash
# run.sh record NIX_INSTANTIATE FILE...   writes the results of real Nix into the files
# run.sh check  BIN FILE...               compares the results of BIN with those in the files
#
# A line "> EXPRESSION" starts a case. The lines below it are its result:
#   = the value, as --eval --strict prints it        ~ a line of stderr that is not part of an error
#   ! the message of the error                       … a trace of the error, without its position
# The traces of the evaluator itself (calls, attributes, list elements) are left out. prelude.txt has the definition of `ctx`.
# An expression with "#lazy" is printed without --strict. In an expression that starts with "random ", this name is the function of random.nix.
set -euo pipefail
mode=$1 bin=$2
shift 2
export NIX_CONF_DIR=/var/empty NIX_USER_CONF_FILES=/dev/null NIX_PATH= NO_COLOR=1 LC_ALL=C.UTF-8
export CASE_ENV=value
here=$(dirname "$0")
prelude=$(cat "$here/prelude.txt")
random=$(cat "$here/random.nix")

evaluate() {
  local flags=(--eval --strict --readonly-mode --show-trace) expression=$1 error start=$prelude
  [[ $expression != random\ * ]] || start="let random = $random; in"
  [[ $expression != *"#lazy"* ]] || flags=(--eval --readonly-mode --show-trace)
  [[ $expression != *"#timestamps"* ]] || flags+=(--extra-experimental-features parse-toml-timestamps)
  [[ $expression != *"#flakes"* ]] || flags+=(--extra-experimental-features flakes)
  [[ $expression != *"#pure"* ]] || flags+=(--option pure-eval true)
  error=$(mktemp)
  timeout $((60 * ${SLOWER:-1})) "$bin" "${flags[@]}" -E "$start $expression" 2> "$error" | sed 's/^/= /' || true
  sed 's/\x1b\[[0-9;]*m//g' "$error" | normalize
  rm -f "$error"
}

normalize() {
  awk '
    function flush() { if (trace != "" && trace !~ skipped) print "… " trace; trace = "" }
    BEGIN { skipped = "^(while calling (the |\047|anonymous lambda)|from call site|while evaluating the attribute .|while evaluating list element at )" }
    state == "" && /^error:$/ { state = "traces"; next }
    state == "" && /^error: / { state = "message"; print "! " substr($0, 8); indent = 0; next }
    state == "" { print "~ " $0; next }
    state == "message" && /^       at «string»:/ { exit }
    state == "message" { print "! " (/^       / ? substr($0, 8) : $0); next }
    /^       … / { flush(); trace = $0; sub(/^ *… /, "", trace); next }
    /^       error: / { flush(); state = "message"; print "! " substr($0, 15); next }
    /^         at «string»:/ { next }
    /^ *[0-9]*\|/ { next }
    /^$/ { next }
    { trace = trace " / " $0 }
  ' | awk '/^! *$/ { blank = blank $0 "\n"; next } { printf "%s", blank; blank = ""; print }'
}

for file; do
  results=$(grep '^> ' "$file" | while IFS= read -r line; do
    echo "$line"
    evaluate "${line#> }" < /dev/null
  done)
  head=$(sed '/^> /,$d' "$file")
  if [ "$mode" = record ]; then
    { [ -z "$head" ] || printf '%s\n' "$head"; printf '%s\n' "$results"; } > "$file.new"
    mv "$file.new" "$file"
  else
    cases=$(grep -c '^> ' "$file")
    if diff -U3 <(sed -n '/^> /,$p' "$file") <(printf '%s\n' "$results") > "$file.diff"; then
      echo "$file: $cases cases, all equal"
    else
      echo "$file: $cases cases, $(grep -c '^[-+]' "$file.diff") different lines, see $file.diff"
      failed=1
    fi
  fi
done
exit "${failed:-0}"
