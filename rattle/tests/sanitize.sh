#!/usr/bin/env bash
# sanitize.sh thread           builds the program with ThreadSanitizer, runs `quick.sh` with it, and counts the races by place
#                              WORKERS=8 threads evaluate, and each cell with work goes to a helper
# sanitize.sh miri [TEST..]    runs unit tests of the evaluator under Miri, each in its own process. Default: all of them
# NIGHTLY is the folder of a nightly Rust with `rust-src` and `miri`. Its first use downloads the crates of the standard library.
# The result of a Miri test is `ok`, `call` (it needs a C function or a socket, which Miri does not have), `time` or `BAD`.
set -eu
. "$(dirname "$0")/lib.sh"
root=$(dirname "$tests")
target=x86_64-unknown-linux-gnu
export NIGHTLY=${NIGHTLY:-/nix/store/gk8bh6d9yq1123yvpzvcaikl3llc5k7z-rust-nightly-complete-with-components-2026-12-22}
export OUT=${OUT:-$root/.build} LIMIT=${LIMIT:-1500}

nightly() { nix develop "$root/.." -c bash -c 'PATH=$NIGHTLY/bin:$PATH; "$@"' - "$@"; }

build_for_threads() {
  cd "$root" || exit
  # The standard library has to be a part of it: its locks tell which thread waits for which.
  RUSTFLAGS="-Zsanitizer=thread" CARGO_TARGET_DIR=$OUT/thread nightly cargo build -p nixeval --features sanitize --release -Zbuild-std --target $target \
    --config profile.release.lto=false --config profile.release.debug=1 --config profile.release.strip=false >&2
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

run_miri_test() {
  local text=$OUT/miri/${1//::/.}.txt code=0 state=ok
  timeout "$LIMIT" cargo miri test -q -p nixeval --lib -- --exact "$1" >"$text" 2>&1 || code=$?
  if [ $code = 124 ]; then state=time
  elif grep -aqE "can't call foreign function|domain 0x1 is unsupported" "$text"; then state=call
  elif ! grep -q '^test result: ok. 1 passed' "$text"; then state=BAD; fi
  echo "$state $1"
}
export -f run_miri_test

run_miri() {
  export CARGO_TARGET_DIR=$OUT/miri/target MIRIFLAGS="-Zmiri-permissive-provenance -Zmiri-disable-isolation -Zmiri-ignore-leaks"
  mkdir -p "$OUT/miri"
  cd "$root"
  [ $# != 0 ] || set -- $(nightly cargo miri test -q -p nixeval --lib -- --list 2>/dev/null | sed -n 's/: test$//p')
  printf '%s\n' "$@" | nightly xargs -P "$JOBS" -I{} bash -c 'run_miri_test {}' | tee "$OUT/miri/results"
  summary "$OUT/miri/results"
  ! grep -q ^BAD "$OUT/miri/results"
}

case ${1:-} in
  thread) run_with_threads ;;
  miri) shift; run_miri "$@" ;;
  *) sed -n '2,6s/^# //p' "$0"; exit 2 ;;
esac
