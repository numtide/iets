#!/usr/bin/env bash
# build.sh MODE [CRATE] [-- WORD...]
#
#   std            compile the standard library, once for each compiler; the other modes do it if they must
#   check CRATE    type check a crate and all those below it
#   dev PROGRAM    a quick build: .build/PROGRAM.dev
#   o3 PROGRAM     all crates optimized as one, debug assertions off: .build/PROGRAM.o3
#   lib CRATE      as o3, but a shared library for a program in C: .build/CRATE.so
#   test CRATE     run the #[test] functions; each WORD is a part of their names
#
# For dev, o3 and lib, the words go to `rattle object`, as in `o3 probe -- --no-fallback`. See README.md.

# Adapted from rusty-rattle's tools/build.sh: MIT, Copyright (c) 2026 T3 Tools Inc., LICENSE.rusty-rattle.
set -euo pipefail

fail() { echo "build.sh: $*" >&2; exit 1; }
usage() { sed -n '/^# build.sh/,/^$/s/^# \{0,1\}//p' "$0" >&2; exit 2; }

mode=${1:-} crate=
case $mode in
  std) shift ;;
  check | dev | o3 | lib | test) crate=${2:-}; [ "$crate" ] || usage; shift 2 ;;
  *) usage ;;
esac
[ "${1:-}" != -- ] || shift

cd "$(dirname "$0")/.."
RATTLE_HOME=${RATTLE_HOME:-$HOME/tmp/rattle}
RATTLE_SRC=${RATTLE_SRC:-$RATTLE_HOME/src/rattle}
[ "${RATTLE:-}" ] || for RATTLE in "$RATTLE_HOME"/bin/rattle{,-stage2}; do [ ! -x "$RATTLE" ] || break; done
[ -x "$RATTLE" ] || fail "there is no compiler at $RATTLE"
OUT=${OUT:-$PWD/.build} LIST=${LIST:-$PWD/crates.list} THREADS=${THREADS:-8}
mkdir -p "$OUT"/{dev,o3,test}
exec 9> "$OUT/lock"
flock -n 9 || { echo "build.sh: waiting for another build in $OUT" >&2; flock 9; }

compiler=$(b2sum -l 64 < "$RATTLE" | cut -d" " -f1)
library=(core os access heap global alloc std)
names=("${library[@]}")
declare -A roots options stem foreign=() c_files deps=(
  [core]="" [os]="core" [access]="core os" [heap]="core access os" [global]="core" [alloc]="core global"
  [std]="core access alloc global heap os"
)
for it in "${library[@]}"; do
  roots[$it]=$RATTLE_SRC/library/$it/src/lib.rt options[$it]="" stem[$it]=$RATTLE_HOME/lib/$compiler/$it
done

# Whether all crates become one optimized object.
is_final() { [[ $mode = o3 || $mode = lib ]]; }

is_library() { [[ " ${library[*]} " == *" $1 "* ]]; }

read_list() {
  local name root words word
  while read -r name root words; do
    [[ $name && $name != \#* ]] || continue
    [ ! "${roots[$name]:-}" ] || fail "two crates are named $name"
    [ -f "$root" ] || fail "$name: there is no file $root"
    names+=("$name")
    roots[$name]=$root deps[$name]="core std" options[$name]="--feature $name/rattle"
    stem[$name]=$OUT/$(is_final && echo o3 || echo dev)/$name
    ! is_final || options[$name]+=" --no-debug-assertions $name"
    for word in $words; do
      case $word in
        +feature=* | +env=*) word=${word#+} options[$name]+=" --${word%%=*} $name/${word#*=}" ;;
        +foreign) foreign[$name]=yes ;;
        +c=*) foreign[$name]=yes c_files[$name]+=" ${word#+c=}" ;;
        +*) fail "$name: there is no option $word" ;;
        *) [ "${roots[$word]:-}" ] || fail "$name: $word has to come before it"; deps[$name]+=" $word" ;;
      esac
    done
  done < "$LIST"
}

# Lists a crate and all those below it, each after its dependencies.
closure() {
  local -A wanted=([$1]=yes)
  local i it dependency found=()
  for ((i = ${#names[@]} - 1; i >= 0; i--)); do
    it=${names[i]}
    [ "${wanted[$it]:-}" ] || continue
    found=("$it" "${found[@]}")
    for dependency in ${deps[$it]}; do wanted[$dependency]=yes; done
  done
  echo "${found[@]}"
}

# timed STEP CRATE COMMAND...
timed() {
  local clock=()
  [ ! "$(type -P time)" ] || clock=("$(type -P time)" -q -a -o "$OUT/times.tsv" -f "$mode\t$1\t$2\t%e\t%U\t%S\t%M")
  "${clock[@]}" nice -n 15 "${@:3}"
}

# run STEP CRATE ARGUMENT...
run() {
  timed "$1" "$2" "$RATTLE" "$1" --crate-name "$2" --library-crates core,os,access,heap,global,alloc,std \
    --threads "$THREADS" "${@:3}"
}

# unless_done KEY_FILE INPUT_TEXT COMMAND... skips the command if its key is that of its last success.
unless_done() {
  local key
  key=$(sha256sum <<< "$2")
  [ "$(cat "$1" 2> /dev/null)" != "$key" ] || return 0
  rm -f "$1"
  "${@:3}"
  echo "$key" > "$1"
}

# step STEP CRATE [INPUT]...
step() {
  local it at=${stem[$2]} outputs inputs=("${@:3}") files=()
  case $1 in
    interface) outputs=(--output "$at.rti" --codegen-output "$at.rtc") ;;
    bodies) outputs=(--output "$at.rtb" --export-output "$at.rtg") ;;
    object) outputs=(--output "$at.rts") ;;
    test-list) outputs=(--output "$at.list") ;;
  esac
  if [ "$1" != object ]; then
    for it in ${deps[$2]}; do inputs+=(--interface "${stem[$it]}.rti" --codegen-interface "${stem[$it]}.rtc"); done
    # shellcheck disable=SC2206 # the options are words
    inputs+=(${options[$2]} "${roots[$2]}")
    mapfile -t files < <(find "$(dirname "${roots[$2]}")" -type f | sort)
  fi
  for it in "${inputs[@]}"; do [ ! -f "$it" ] || files+=("$it"); done
  unless_done "$at.$1.key" "$compiler ${inputs[*]} $(sha256sum "${files[@]}")" run "$1" "$2" "${outputs[@]}" "${inputs[@]}"
}

# object CRATE [OPTION]... For -O3 it reads the whole bodies of the crates below, else only what those export.
object() {
  local it extension=rtg inputs=("${stem[$1]}.rtb" "${@:2}")
  [[ " ${*:2} " != *" -O3 "* ]] || extension=rtb
  for it in $(closure "$1"); do [ "$it" = "$1" ] || inputs+=("${stem[$it]}.$extension"); done
  step object "$1" "${inputs[@]}"
}

build_library() {
  local it
  mkdir -p "$(dirname "${stem[std]}")"
  exec 8> "${stem[std]}.lock"
  flock 8
  for it in "${library[@]}"; do
    step interface "$it"
    step bodies "$it"
    object "$it" -O3
  done
  touch "${stem[std]}.done"
  exec 8>&-
}

check() {
  local it
  for it in $(closure "$1"); do is_library "$it" || { step interface "$it"; step bodies "$it"; }; done
}

# image CRATE PROGRAM: all the C code, in an executable that lacks the program.
image() {
  local it cc sources=()
  # shellcheck disable=SC2206 # the names are words
  for it in $(closure "$1"); do sources+=(${c_files[$it]:-}); done
  local shape=(-static -no-pie)
  if [ "$mode" = lib ]; then
    shape=(-shared -fPIC -Wl,-z,nodelete)
    CC=${LIB_CC:-gcc}
  elif [ ! "${CC:-}" ]; then
    CC=$PWD/.build/cc/bin/x86_64-unknown-linux-musl-cc
    [ -x "$CC" ] || nix build --inputs-from .. 'nixpkgs#pkgsStatic.stdenv.cc^out' --out-link .build/cc
  fi
  # Without this, the C compiler of nixpkgs adds PIE, fortify and stack protector options.
  export NIX_HARDENING_ENABLE=
  cc=("$CC" "${shape[@]}" -O2 -march=x86-64-v3 -Wall -Wextra -Werror "$2.imports.o" "${sources[@]}" -o "$2.image")
  run imports "$1" --output "$2.imports.o" "${objects[@]}"
  unless_done "$2.image.key" "${cc[*]} $(cat "$2.imports.o" "${sources[@]}" | sha256sum)" timed image "$1" "${cc[@]}"
}

# program CRATE PROGRAM [OPTION]... compiles all its crates and links them.
program() {
  local it objects=() with_image=()
  rm -f "$2"  # so that nobody runs an old program after an error
  check "$1"
  if is_final; then
    object "$1" -O3 --whole-program "${@:3}"
    objects=("${stem[$1]}.rts")
  else
    for it in $(closure "$1"); do
      is_library "$it" || object "$it" "${@:3}"
      objects+=("${stem[$it]}.rts")
    done
  fi
  for it in $(closure "$1"); do
    if [ "${foreign[$it]:-}" ]; then image "$1" "$2"; with_image=(--image "$2.image"); break; fi
  done
  # A program that loads a library gives its threads the usual stacks, not those of a program of Rattle.
  [ "$mode" != lib ] || with_image+=(--stack-size $((64 << 20)) --foreign-stack $((1 << 20)))
  run link "$1" --unproved "${with_image[@]}" --output "$2" "${objects[@]}"
  chmod +x "$2"
}

[ -f "${stem[std]}.done" ] || build_library
[ "$mode" != std ] || exit 0
read_list
[ "${roots[$crate]:-}" ] || fail "$LIST has no crate $crate"

case $mode in
  check) check "$crate" ;;
  dev | o3)
    program "$crate" "$OUT/$crate.$mode" "$@"
    ls -l "$OUT/$crate.$mode"
    ;;
  lib)
    program "$crate" "$OUT/$crate.so" "$@"
    ls -l "$OUT/$crate.so"
    ;;
  test)
    # The harness is a program that depends on the crate, which is built again with its tests.
    stem[$crate]=$OUT/test/$crate options[$crate]+=" --tests"
    names+=(harness)
    roots[harness]=tools/harness/main.rs deps[harness]="core std $crate" options[harness]="" stem[harness]=$OUT/test/$crate.harness
    program harness "$OUT/test/$crate.run"
    step test-list "$crate"
    THREADS=$THREADS tools/run_tests.sh "$OUT/test/$crate.run" "${stem[$crate]}.list" "$@"
    ;;
esac
