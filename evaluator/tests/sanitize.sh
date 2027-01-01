#!/usr/bin/env bash
# sanitize.sh thread           builds the program with ThreadSanitizer, runs `quick.sh` with it, and counts the races by place
#                              WORKERS=8 threads evaluate, and each cell with work goes to a helper
# sanitize.sh miri [LINE..]    runs unit tests under Miri, each in its own process. Default: the lines "PACKAGE TEST" of the file
#                              `miri`. All of these have to pass: a test that cannot run in Miri has no place in this file
# sanitize.sh order [PACKAGE TEST..]   runs the unit tests of protocols between threads under Miri, each with the SEEDS=0..16. In each
#                              run, an atomic read can give another value that the memory model allows. x86-64 shows few of them
# sanitize.sh miri-all         runs all unit tests, to make this file again: $OUT/miri/results has "STATE SECONDS PACKAGE TEST"
# NIGHTLY is the folder of a nightly Rust with `rust-src` and `miri`. Default: the one of the flake. Its first use downloads the
# crates of the standard library.
# The state of a Miri test is `ok`, `call` (it needs a call or an instruction that Miri does not have), `time` or `BAD`.
set -eu
. "$(dirname "$0")/lib.sh"
root=$(dirname "$tests")
target=$(uname -m)-unknown-linux-gnu
export FLAKE=${FLAKE:-$(dirname "$root")}
export NIGHTLY=${NIGHTLY:-$(nix build --no-link --print-out-paths "$FLAKE#legacyPackages.$(uname -m)-linux.rustNightly")}
export OUT=${OUT:-$root/.build} LIMIT=${LIMIT:-300}

nightly() { nix develop "$FLAKE" -c bash -c 'PATH=$NIGHTLY/bin:$PATH; "$@"' - "$@"; }

# On ARM, the runtime of ThreadSanitizer calls the atomic functions of `compiler_builtins` before it is ready. -Zbuild-std gives these
# its checks, so the program would crash at its start. Those of gcc have no checks, and they come before the weak ones of Rust.
plain_atomics() {
  local library dir=$OUT/thread/atomics
  library=$(nightly cc -print-libgcc-file-name)
  rm -rf "$dir"; mkdir -p "$dir"
  # shellcheck disable=SC2046
  (cd "$dir" && nightly ar x "$library" $(nightly ar t "$library" | grep -E '^((cas|swp|ldadd|ldclr|ldeor|ldset)_|lse|cpuinfo)') && nightly ld -r -o all.o ./*.o)
  echo "$dir/all.o"
}

build_for_threads() {
  local flags='"-Zsanitizer=thread"'
  cd "$root" || exit
  [ "$(uname -m)" != aarch64 ] || flags+=",\"-Clink-arg=$(plain_atomics)\""
  # The standard library has to be a part of it: its locks tell which thread waits for which.
  # Cargo adds the flag to those of .cargo/config.toml, so this is the code that we ship. $RUSTFLAGS would replace them, and
  # `build.rustflags` has no effect beside them.
  unset RUSTFLAGS
  CARGO_TARGET_DIR=$OUT/thread nightly cargo build -p nixeval --features sanitize --release -Zbuild-std --target $target \
    --config "target.'cfg(target_arch = \"$(uname -m)\")'.rustflags=[$flags]" --config profile.release.lto=false --config profile.release.debug=1 \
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
  # ThreadSanitizer needs up to ten times the memory of the program.
  export WAYS=$OUT/thread/ways SLOWER=30 LARGER=8 NIXEVAL_WORKERS=${WORKERS:-8} NIXEVAL_START=0 NIXEVAL_BATCH=1 QUICK=$OUT/thread/quick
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

order_tests="par::schedule::order::a_new_task_wakes_a_helper par::schedule::order::a_key_comes_with_its_value
  par::schedule::order::a_number_comes_with_its_thing collect::team::tests::a_pool_ends_when_all_work_is_done
  collect::team::tests::jobs_wait_for_those_before_them collect::team::tests::jobs_that_end_together_are_done
  $(printf 'par::schedule::order::real::%s ' a_published_word two_published_words a_published_address the_end_of_a_thunk_of_the_main_thread \
    the_end_of_a_thunk_of_a_helper a_slot_that_gets_its_cell what_a_lock_protects)"

# run_orders PACKAGE TEST..
run_orders() {
  local package=$1 text code=0; shift
  text=$OUT/miri/order.$package.txt
  mkdir -p "$OUT/miri"
  cd "$root" || return
  # Tree Borrows takes `&NumberMap` for a read of all its fields, also of those that only a thread with the lock uses.
  CARGO_TARGET_DIR=$OUT/miri/target MIRIFLAGS="-Zmiri-disable-stacked-borrows -Zmiri-permissive-provenance -Zmiri-disable-isolation
    -Zmiri-ignore-leaks -Zmiri-many-seeds=${SEEDS:-0..16}" timeout "$LIMIT" \
    bash -c 'nightly cargo miri test -q -p "$@"' - "$package" --lib -- --exact "$@" >"$text" 2>&1 || code=$?
  # The lines of two runs can be mixed.
  echo "$package: $(grep -o "running $# test" "$text" | wc -l) runs of $# tests, with the exit status $code. The details are in $text"
  [ $code = 0 ] && grep -q "running $# test" "$text"
}
export -f nightly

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
  order)
    shift
    if [ $# != 0 ]; then run_orders "$@"; exit; fi
    # shellcheck disable=SC2086
    run_orders native host::desk::tests::who_sees_the_limit_sees_the_reason && run_orders nixeval $order_tests ;;
  miri-all) mapfile -t lines < <(all_miri_tests); run_miri "${lines[@]}" ;;
  *) sed -n '2,12s/^# //p' "$0"; exit 2 ;;
esac
