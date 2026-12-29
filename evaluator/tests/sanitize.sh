#!/usr/bin/env bash
# sanitize.sh thread           builds the program with ThreadSanitizer, runs `quick.sh` with it, and counts the races by place
#                              WORKERS=8 threads evaluate, and each cell with work goes to a helper
# sanitize.sh miri [LINE..]    runs unit tests under Miri, each in its own process. Default: the lines "PACKAGE TEST" of the file
#                              `miri`. All of these have to pass: a test that cannot run in Miri has no place in this file
# sanitize.sh miri-all         runs all unit tests, to make this file again: $OUT/miri/results has "STATE SECONDS PACKAGE TEST"
# NIGHTLY is the folder of a nightly Rust with `rust-src` and `miri`. Default: the one of the flake. Its first use downloads the
# crates of the standard library.
# The state of a Miri test is `ok`, `call` (it needs a call or an instruction that Miri does not have), `time` or `BAD`.
set -eu
. "$(dirname "$0")/lib.sh"
root=$(dirname "$tests")
target=$(uname -m)-unknown-linux-gnu
export NIGHTLY=${NIGHTLY:-$(nix build --no-link --print-out-paths "$root/..#legacyPackages.$(uname -m)-linux.rustNightly")}
export OUT=${OUT:-$root/.build} LIMIT=${LIMIT:-300}

nightly() { nix develop "$root/.." -c bash -c 'PATH=$NIGHTLY/bin:$PATH; "$@"' - "$@"; }

build_for_threads() {
  cd "$root" || exit
  # The standard library has to be a part of it: its locks tell which thread waits for which.
  # Cargo adds the flag to those of .cargo/config.toml, so this is the code that we ship. $RUSTFLAGS would replace them, and
  # `build.rustflags` has no effect beside them.
  unset RUSTFLAGS
  CARGO_TARGET_DIR=$OUT/thread nightly cargo build -p nixeval --features sanitize --release -Zbuild-std --target $target \
    --config "target.'cfg(target_arch = \"$(uname -m)\")'.rustflags=[\"-Zsanitizer=thread\"]" --config profile.release.lto=false --config profile.release.debug=1 \
    --config profile.release.strip=false >&2
  echo "$OUT/thread/$target/release/nixeval"
}

run_with_threads() {
  local bin races=$OUT/thread/races symbolizer code=0
  bin=$(build_for_threads)
  symbolizer=${SYMBOLIZER:-$(command -v llvm-symbolizer || true)}
  rm -rf "$races"; mkdir -p "$races"
  # A race must not change the exit status, or each case with one fails.
  export TSAN_OPTIONS="exitcode=0 log_path=$races/race ${symbolizer:+external_symbolizer_path=$symbolizer}"
  # The others have one thread, or add nothing to these two.
  grep -E '^(race|stops) ' "$tests/ways/ways" >"$OUT/thread/ways"
  export WAYS=$OUT/thread/ways SLOWER=30 NIXEVAL_WORKERS=${WORKERS:-8} NIXEVAL_START=0 NIXEVAL_BATCH=1 QUICK=$OUT/thread/quick
  "$tests/quick.sh" "$bin" || code=1
  cat "$races"/* 2>/dev/null | sed -n 's/^SUMMARY: ThreadSanitizer: //p' | sort | uniq -c | sort -rn
  echo "$(find "$races" -type f | wc -l) programs had a race. The details are in $races"
  [ $code = 0 ] && [ -z "$(ls "$races")" ]
}

# run_miri_test "PACKAGE TEST"
run_miri_test() {
  local package=${1% *} test=${1#* } text code=0 state=ok start=$SECONDS
  text=$OUT/miri/$package.${test//::/.}.txt
  timeout "$LIMIT" cargo miri test -q -p "$package" --lib -- --exact --include-ignored "$test" >"$text" 2>&1 || code=$?
  if [ $code = 124 ]; then state=time
  elif grep -aqE "can't call foreign function|unsupported operation" "$text"; then state=call
  elif ! grep -q '^test result: ok. 1 passed' "$text"; then state=BAD; fi
  echo "$state $((SECONDS - start)) $1"
}
export -f run_miri_test

run_miri() {
  # `par::read` and its friends read through a shared reference what another thread writes: only the rules of Tree Borrows allow it.
  export CARGO_TARGET_DIR=$OUT/miri/target
  export MIRIFLAGS="-Zmiri-tree-borrows -Zmiri-permissive-provenance -Zmiri-disable-isolation -Zmiri-ignore-leaks"
  mkdir -p "$OUT/miri"
  cd "$root"
  local count=$#
  nightly cargo miri test -q -p nixeval -p native --lib --no-run >"$OUT/miri/build.txt" 2>&1 || { tail -40 "$OUT/miri/build.txt"; return 1; }
  printf '%s\n' "$@" | nightly xargs -P "$JOBS" -d '\n' -I{} bash -c 'run_miri_test "$1"' - {} | tee "$OUT/miri/results"
  echo "$(summary "$OUT/miri/results") of $count tests"
  [ "$count" -gt 0 ] && [ "$(grep -c '^ok ' "$OUT/miri/results")" = "$count" ]
}

all_miri_tests() {
  local package
  cd "$root"
  export CARGO_TARGET_DIR=$OUT/miri/target
  for package in nixeval native; do
    nightly cargo miri test -q -p "$package" --lib -- --list 2>/dev/null | sed -n "s/: test$//; T; s/^/$package /p"
  done
}

case ${1:-} in
  thread) run_with_threads ;;
  miri) shift; [ $# != 0 ] || mapfile -t lines < <(grep -v '^#' "$tests/miri"); run_miri "${@:-${lines[@]}}" ;;
  miri-all) mapfile -t lines < <(all_miri_tests); run_miri "${lines[@]}" ;;
  *) sed -n '2,10s/^# //p' "$0"; exit 2 ;;
esac
